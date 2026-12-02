// Copyright 2026 AsterSQL.
//! Independent PostgreSQL 3.0/3.2 negotiation and connection lifecycle.
use crate::conn::{
    AUTH_NATIVE_PASSWORD, AuthIdentity, AuthRequest, CancellationToken, ConnectionDomain,
    SessionDriver, TiDBContext,
};
use crate::pg_protocol::{MAX_STARTUP_LENGTH, PROTOCOL_VERSION_30, parse_startup};
use crate::pg_scram::{ClientFirst, FinalError, MECHANISM, VerifiedScramIdentity};
use crate::pg_transport::{PG_IO_TIMEOUT, PgDeadlineIo, PgShutdown, PgTransport};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SSL_REQUEST: u32 = 80877103;
const GSS_REQUEST: u32 = 80877104;
const CANCEL_REQUEST: u32 = 80877102;
const MAX_MESSAGE: usize = 1 << 20;
// Count both frontend SCRAM frames, including the tag and length fields.
const MAX_SCRAM_WIRE_BYTES: usize = 8 * 1024;
const AUTHENTICATION_FAILURE: &str = "password authentication failed";

#[derive(Clone, Copy)]
pub(crate) enum FrontendPhase {
    Sasl,
    Ready,
}

// The target backend's startup version determines the cancellation format;
// CancelRequest itself carries no protocol version.
fn cancel_key_length(protocol_version: u32) -> usize {
    if protocol_version == PROTOCOL_VERSION_30 {
        4
    } else {
        32
    }
}

struct Active {
    connection_id: u64,
    protocol_version: u32,
    key: Vec<u8>,
    context: Arc<dyn TiDBContext>,
    // Cancellation is accepted only during a command. An idle cancellation
    // must not poison the next command in the canonical context.
    executing: bool,
    catalog_cancel: Arc<CancellationToken>,
}
#[derive(Default)]
pub struct PgService {
    startup_epoch_micros: u128,
    stopped: AtomicBool,
    accept: Mutex<Option<JoinHandle<()>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    sockets: Mutex<HashMap<u64, PgShutdown>>,
    active: Mutex<HashMap<u32, Active>>,
    #[cfg(test)]
    pub(crate) scram_signature_probe:
        Mutex<Option<crate::pg_client_integration_test::ScramSignatureProbe>>,
}
impl PgService {
    #[cfg(test)]
    pub(crate) fn resource_counts(&self) -> (usize, usize, usize) {
        (
            self.active.lock().unwrap().len(),
            self.sockets.lock().unwrap().len(),
            self.workers.lock().unwrap().len(),
        )
    }

    #[cfg(test)]
    pub(crate) fn executing_for_test(&self, pid: u32) -> bool {
        self.active
            .lock()
            .unwrap()
            .get(&pid)
            .is_some_and(|entry| entry.executing)
    }
    #[cfg(test)]
    pub(crate) fn result_events_for_test(&self, pid: u32) -> Vec<String> {
        let context = self
            .active
            .lock()
            .unwrap()
            .get(&pid)
            .unwrap()
            .context
            .clone();
        context.result_events_for_test()
    }

    pub fn start(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
    ) -> io::Result<Arc<Self>> {
        Self::start_with_tls(listener, driver, domain, require_secure_transport, || None)
    }

    pub(crate) fn start_with_tls(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
        tls_config: impl Fn() -> Option<Arc<rustls::ServerConfig>> + Send + 'static,
    ) -> io::Result<Arc<Self>> {
        Self::start_with_tls_deadline(
            listener,
            driver,
            domain,
            require_secure_transport,
            tls_config,
            PG_IO_TIMEOUT,
        )
    }

    pub(crate) fn start_with_tls_deadline(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
        tls_config: impl Fn() -> Option<Arc<rustls::ServerConfig>> + Send + 'static,
        handshake_timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        listener.set_nonblocking(true)?;
        let service = Arc::new(Self {
            startup_epoch_micros: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_micros(),
            ..Self::default()
        });
        let owner = service.clone();
        let worker = thread::Builder::new()
            .name("astersql-pg-accept".into())
            .spawn(move || {
                while !owner.stopped.load(Ordering::Acquire) {
                    owner.reap_finished_workers();
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let accepted = Instant::now();
                            let id = domain.next_connection_id();
                            let Ok(control) = PgShutdown::new(&stream) else {
                                domain.release_connection_id(id);
                                continue;
                            };
                            owner.sockets.lock().unwrap().insert(id, control);
                            let connection_owner = owner.clone();
                            let driver = driver.clone();
                            let connection_domain = domain.clone();
                            let tls_config = tls_config();
                            let deadline =
                                tls_config.as_ref().map(|_| accepted + handshake_timeout);
                            let result = thread::Builder::new()
                                .name(format!("astersql-pg-{id}"))
                                .spawn(move || {
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream.set_read_timeout(Some(PG_IO_TIMEOUT));
                                    let _ = stream.set_write_timeout(Some(PG_IO_TIMEOUT));
                                    let mut socket =
                                        PgTransport::Plain(PgDeadlineIo::new(stream, deadline));
                                    let result = connection_owner.negotiate(
                                        &mut socket,
                                        id,
                                        driver.as_ref(),
                                        require_secure_transport,
                                        tls_config.as_ref(),
                                    );
                                    if let Err(error) = result
                                        && socket.can_write_pg()
                                    {
                                        let _ = write_connection_failure(&mut socket, &error);
                                    }
                                    socket.close();
                                    connection_owner.sockets.lock().unwrap().remove(&id);
                                    connection_domain.release_connection_id(id);
                                });
                            match result {
                                Ok(worker) => owner.workers.lock().unwrap().push(worker),
                                Err(_) => {
                                    owner.sockets.lock().unwrap().remove(&id);
                                    domain.release_connection_id(id);
                                }
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(_) => break,
                    }
                }
            })?;
        *service.accept.lock().unwrap() = Some(worker);
        Ok(service)
    }

    fn reap_finished_workers(&self) {
        let socket_count = self.sockets.lock().unwrap().len();
        let mut workers = self.workers.lock().unwrap();
        // Each worker unregisters its socket before exiting. Skip the scan
        // while every tracked worker still has a registered socket.
        if workers.len() <= socket_count {
            return;
        }
        let mut index = 0;
        while index < workers.len() {
            if workers[index].is_finished() {
                let _ = workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
    }

    pub fn close(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(worker) = self.accept.lock().unwrap().take() {
            let _ = worker.join();
        }
        for active in self.active.lock().unwrap().values() {
            active.catalog_cancel.cancel();
            active.context.cancel();
        }
        for socket in self.sockets.lock().unwrap().values() {
            socket.shutdown();
        }
        for worker in std::mem::take(&mut *self.workers.lock().unwrap()) {
            let _ = worker.join();
        }
    }
    fn negotiate(
        &self,
        socket: &mut PgTransport,
        id: u64,
        driver: &dyn SessionDriver,
        secure: bool,
        tls_config: Option<&Arc<rustls::ServerConfig>>,
    ) -> io::Result<()> {
        // Each plaintext probe is allowed once. A refused GSS probe may be
        // followed by SSL, but TLS ends encryption negotiation.
        let mut ssl = false;
        let mut gss = false;
        let startup = loop {
            let packet = read_initial(socket)?;
            let code = u32::from_be_bytes(packet[4..8].try_into().unwrap());
            match code {
                SSL_REQUEST | GSS_REQUEST => {
                    if socket.tls_state().is_some() {
                        return Err(invalid("encryption request inside TLS"));
                    }
                    let seen = if code == SSL_REQUEST {
                        &mut ssl
                    } else {
                        &mut gss
                    };
                    if *seen {
                        return Err(invalid("repeated encryption request"));
                    }
                    *seen = true;
                    match (code, tls_config) {
                        (SSL_REQUEST, Some(config)) => socket.upgrade_tls(config.clone())?,
                        _ => socket.write_all(b"N")?,
                    }
                }
                CANCEL_REQUEST => {
                    socket.finish_negotiation()?;
                    if !(16..=268).contains(&packet.len()) {
                        return Err(invalid("invalid cancel key length"));
                    }
                    let pid = u32::from_be_bytes(packet[8..12].try_into().unwrap());
                    self.cancel(pid, &packet[12..]);
                    return Ok(());
                }
                _ => {
                    socket.finish_negotiation()?;
                    match parse_startup(&packet) {
                        Ok(startup) => break startup,
                        Err(error) => {
                            write_error(socket, "FATAL", "0A000", &error.to_string())?;
                            return Ok(());
                        }
                    }
                }
            }
        };
        let tls_state = socket.tls_state();
        if secure && tls_state.is_none() {
            write_error(
                socket,
                "FATAL",
                "08004",
                "PostgreSQL secure transport is required",
            )?;
            return Ok(());
        }
        let Some(user) = startup.parameters.get("user").filter(|s| !s.is_empty()) else {
            return Err(invalid("startup user is required"));
        };
        for (name, value) in &startup.parameters {
            let supported = matches!(name.as_str(), "user" | "database" | "application_name" | "search_path" | "options")
                || (name == "client_encoding"
                    && matches!(value.to_ascii_uppercase().as_str(), "UTF8" | "UTF-8"))
                // The text codec uses ISO dates. JDBC requests ISO at startup;
                // reject alternate formats rather than advertising unsupported output.
                || (name.eq_ignore_ascii_case("intervalstyle")
                    && astersql_types::pg_temporal::PgIntervalStyle::parse(value).is_some())
                || (name.eq_ignore_ascii_case("datestyle")
                    && matches!(value.to_ascii_uppercase().as_str(), "ISO" | "ISO, MDY"))
                // Positive extra_float_digits requests shortest round-trip output,
                // which is already the native float text encoding.
                || (name == "extra_float_digits" && matches!(value.as_str(), "1" | "2" | "3"))
                || (name.eq_ignore_ascii_case("timezone")
                    && !value.is_empty()
                    && value.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || b"/_+-:.".contains(&byte)
                    }));
            if !supported {
                write_error(socket, "FATAL", "0A000", "unsupported startup parameter")?;
                return Ok(());
            }
        }
        let pg_session = match crate::pg_session::PgSession::from_startup_options(
            startup.parameters.get("search_path").map(String::as_str),
            startup.parameters.get("options").map(String::as_str),
        ) {
            Ok(session) => session,
            Err((state, _)) => {
                write_error(socket, "FATAL", state, "invalid PostgreSQL startup options")?;
                return Ok(());
            }
        };
        let pid = astersql_expression::pg_backend_pid(id)
            .ok_or_else(|| invalid("missing PostgreSQL connection identity"))?
            as u32;
        let peer_host = socket.peer_addr()?.ip().to_string();
        // Use one deadline across both SCRAM rounds and the startup handoff.
        socket.begin_authentication(Instant::now() + PG_IO_TIMEOUT)?;
        // Open without a database, then select it only after authentication.
        let context = match driver.open_ctx_with_dialect(
            id,
            0,
            45,
            "",
            tls_state.as_ref(),
            astersql_parser_ast::SqlDialect::PostgreSQL,
        ) {
            Ok(c) => c,
            Err(_) => {
                write_error(
                    socket,
                    "FATAL",
                    "08006",
                    "could not open PostgreSQL session",
                )?;
                return Ok(());
            }
        };
        let result = (|| {
            socket.check_deadline()?;
            let scram_final = if context.pg_uses_legacy_startup_auth(user) {
                // The driver explicitly selects the existing bootstrap/native path
                // before any SASL exchange starts.
                let Ok(plugin) = context.auth_plugin_for_user(user, &peer_host) else {
                    write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
                    return Ok(false);
                };
                if plugin != AUTH_NATIVE_PASSWORD {
                    write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
                    return Ok(false);
                }
                let request = AuthRequest {
                    identity: AuthIdentity {
                        username: user.clone(),
                        hostname: peer_host,
                        plugin,
                    },
                    auth_data: Vec::new(),
                    salt: Vec::new(),
                    tls_state,
                    attributes: BTreeMap::new(),
                };
                if context.authenticate(&request).is_err() {
                    write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
                    return Ok(false);
                }
                None
            } else {
                let Some((signature, identity)) =
                    scram_exchange(socket, context.as_ref(), user, &peer_host)?
                else {
                    return Ok(false);
                };
                socket.check_deadline()?;
                if context.pg_finish_scram(identity).is_err() {
                    write_error(
                        socket,
                        "FATAL",
                        "08006",
                        "could not establish PostgreSQL session identity",
                    )?;
                    return Ok(false);
                }
                Some(signature)
            };
            socket.check_deadline()?;
            if let Some(db) = startup.parameters.get("database").filter(|s| !s.is_empty()) {
                if let Err(e) = context.use_db(db, &CancellationToken::new()) {
                    let state = if matches!(&e, crate::conn::ConnError::PgFunction(_)) {
                        sqlstate(&e)
                    } else {
                        "3D000"
                    };
                    let message = match state {
                        "42501" => "permission denied for database",
                        "55000" => "database is not currently accepting connections",
                        "0A000" => {
                            "database connection policy requires explicit administrator migration"
                        }
                        _ => "could not select PostgreSQL startup database",
                    };
                    write_error(socket, "FATAL", state, message)?;
                    return Ok(false);
                }
            }
            socket.check_deadline()?;
            let time_zone = startup
                .parameters
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("timezone"))
                .map_or("UTC", |(_, value)| value.as_str());
            // Startup values above are restricted to timezone name characters,
            // so this literal cannot introduce SQL or alter session sql_mode.
            if context
                .execute_query(
                    &format!("SET time_zone = '{time_zone}'"),
                    false,
                    &CancellationToken::new(),
                )
                .is_err()
            {
                write_error(socket, "FATAL", "22023", "could not set startup time zone")?;
                return Ok(false);
            }
            if let Some((_, value)) = startup
                .parameters
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("intervalstyle"))
            {
                context
                    .pg_interval_style(Some(
                        astersql_types::pg_temporal::PgIntervalSetting::Startup(
                            astersql_types::pg_temporal::PgIntervalStyle::parse(value).unwrap(),
                        ),
                    ))
                    .map_err(|_| invalid("could not set startup interval style"))?;
            }
            // Apply the authenticated connection's initial path before ReadyForQuery.
            if pg_session
                .effective_explicit_path(context.as_ref())
                .is_err()
            {
                write_error(
                    socket,
                    "FATAL",
                    "08006",
                    "could not resolve startup search path",
                )?;
                return Ok(false);
            }
            let key_length = cancel_key_length(startup.protocol_version);
            let mut key = vec![0; key_length];
            rustls::crypto::aws_lc_rs::default_provider()
                .secure_random
                .fill(&mut key)
                .map_err(|_| invalid("secure random unavailable"))?;
            {
                let mut registry = self.active.lock().unwrap();
                socket.check_deadline()?;
                if let std::collections::hash_map::Entry::Vacant(entry) = registry.entry(pid) {
                    entry.insert(Active {
                        connection_id: id,
                        protocol_version: startup.protocol_version,
                        key: key.clone(),
                        context: context.clone(),
                        executing: false,
                        catalog_cancel: Arc::new(CancellationToken::new()),
                    });
                } else {
                    write_error(
                        socket,
                        "FATAL",
                        "53300",
                        "PostgreSQL backend identity is in use",
                    )?;
                    return Ok(false);
                }
            }
            if let Some(message) = scram_final {
                #[cfg(test)]
                let message = match self.scram_signature_probe.lock().unwrap().as_mut() {
                    Some(probe) => probe.final_message(message),
                    None => message,
                };
                write_authentication(socket, 12, message.as_bytes())?;
            }
            write_authentication(socket, 0, b"")?;
            // PG protocol compatibility baseline; retain the product identity.
            for (name, value) in [
                ("client_encoding", "UTF8"),
                ("server_encoding", "UTF8"),
                ("standard_conforming_strings", "on"),
                ("DateStyle", "ISO, MDY"),
                ("TimeZone", time_zone),
                ("server_version", astersql_expression::pg_server_version()),
            ] {
                let mut body = name.as_bytes().to_vec();
                body.push(0);
                body.extend_from_slice(value.as_bytes());
                body.push(0);
                write_message(socket, b'S', &body)?;
            }
            let mut body = pid.to_be_bytes().to_vec();
            body.extend_from_slice(&key);
            write_message(socket, b'K', &body)?;
            write_message(
                socket,
                b'Z',
                if context.in_transaction() { b"T" } else { b"I" },
            )?;
            socket.finish_authentication()?;
            socket.set_read_timeout(Some(context.wait_timeout()))?;
            let mut extended = crate::pg_extended::Extended::new(self.startup_epoch_micros);
            extended.session = pg_session;
            loop {
                let (tag, body) = match read_message(socket, FrontendPhase::Ready) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(true),
                    Err(e) => return Err(e),
                };
                #[cfg(test)]
                if let Some(probe) = self.scram_signature_probe.lock().unwrap().as_mut() {
                    probe.frontend_message(tag);
                }
                if tag == b'X' && body.is_empty() {
                    return Ok(true);
                }
                // Every Execute, including a resumed portal, participates in
                // the existing active-command cancellation generation.
                let mut handle = || {
                    extended.handle(tag, &body, socket, &context, |statement, args, catalog| {
                        if let Some(catalog) = catalog {
                            return Ok(catalog.execute(context.as_ref(), &self.catalog_cancel(pid)));
                        }
                        let cancel = self.catalog_cancel(pid);
                        let result = context.execute_prepared_streaming(statement, args, &cancel);
                        // The shared executor can reset its SQLKiller while
                        // initializing statement memory arbitration. Preserve
                        // this Execute's cancellation until its result boundary,
                        // before publishing success or committing at Sync.
                        if result.is_ok() && cancel.is_cancelled() {
                            return Ok(Err(crate::conn::ConnError::Session(
                                "Query execution was interrupted".to_owned(),
                            )));
                        }
                        Ok(result)
                    })
                };
                let handled = if tag == b'E' {
                    self.with_query(pid, |_| handle())??
                } else {
                    handle()?
                };
                if handled {
                    continue;
                }
                if tag == b'Q' {
                    extended.session.relation_error_position = None;
                    extended.session.function_error_hint = None;
                    extended.session.error_detail = None;
                    extended.reset_unnamed(&context);
                    let sql = body
                        .strip_suffix(&[0])
                        .filter(|sql| !sql.contains(&0))
                        .and_then(|sql| std::str::from_utf8(sql).ok());
                    if let Some(sql) = sql {
                        if self.query_block(socket, pid, sql, &mut extended.session)? {
                            continue;
                        }
                        if let Some(result) = extended.deallocate_query(sql, &context) {
                            match result {
                                Ok(()) => write_message(socket, b'C', b"DEALLOCATE\0")?,
                                Err((state, message)) => {
                                    extended.session.record_error(context.as_ref());
                                    write_error(socket, "ERROR", state, &message)?;
                                }
                            }
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        let session_query = crate::pg_session::SessionQuery::parse(sql);
                        if let Ok(Some(query)) = &session_query {
                            if let Err((state, message)) =
                                extended.session.check_session_transaction_command(
                                    Some(query.command()),
                                    Some(query),
                                    context.as_ref(),
                                )
                            {
                                extended.session.record_error(context.as_ref());
                                write_error(socket, "ERROR", state, &message)?;
                                write_message(
                                    socket,
                                    b'Z',
                                    &[extended.session.transaction_status(context.as_ref())],
                                )?;
                                continue;
                            }
                            for (tag, body) in query.notices(context.as_ref()) {
                                write_message(socket, tag, &body)?;
                            }
                            match self.with_query(pid, |context| {
                                extended.session.execute(query, context.as_ref())
                            })? {
                                Ok(result) => {
                                    for (tag, body) in extended.session.take_database_notices() {
                                        write_message(socket, tag, &body)?;
                                    }
                                    crate::pg_result::write_result(
                                        socket,
                                        &result,
                                        query.command(),
                                        crate::pg_result::interval_style(&result, context.as_ref())
                                            .map_err(io::Error::other)?,
                                    )?;
                                }
                                Err(error) => {
                                    // These sequence failures arise during execution,
                                    // after the simple-query result descriptor.
                                    if matches!(
                                        query,
                                        crate::pg_session::SessionQuery::Sequence(_, Some(_))
                                    ) && matches!(
                                        sqlstate(&error),
                                        "55000" | "2200H" | "22003" | "42501" | "42809"
                                    ) {
                                        let m = query.metadata();
                                        let result = crate::conn::QueryResult {
                                            columns: m.columns,
                                            native_types: m.native_types,
                                            column_origins: m.column_origins,
                                            catalog_column_origins: m.catalog_column_origins,
                                            ..Default::default()
                                        };
                                        let messages = crate::pg_result::encode_formats(
                                            &result,
                                            query.command(),
                                            &[],
                                        )
                                        .map_err(io::Error::other)?;
                                        write_message(socket, messages[0].0, &messages[0].1)?;
                                    }
                                    extended.session.record_error(context.as_ref());
                                    if let Some(hint) = temporal_error_hint(&error) {
                                        write_function_error(
                                            socket,
                                            sqlstate(&error),
                                            &error.to_string(),
                                            None,
                                            Some(hint),
                                        )?;
                                    } else if let Some(detail) = temporal_error_detail(&error) {
                                        write_error_detail(
                                            socket,
                                            sqlstate(&error),
                                            &error.to_string(),
                                            detail,
                                        )?;
                                    } else if let crate::conn::ConnError::PgFunction(function) =
                                        &error
                                    {
                                        let position = function.position.and_then(|offset| {
                                            sql.get(..offset)
                                                .map(|prefix| prefix.chars().count() + 1)
                                        });
                                        write_function_error_with_severity(
                                            socket,
                                            "ERROR",
                                            function.state,
                                            &function.message,
                                            position,
                                            function.hint,
                                            function.detail,
                                        )?;
                                    } else if let crate::conn::ConnError::PgArray(array) = &error {
                                        let position = array.position.and_then(|offset| {
                                            sql.get(..offset)
                                                .map(|prefix| prefix.chars().count() + 1)
                                        });
                                        write_sql_error(
                                            socket,
                                            array.state,
                                            &error.to_string(),
                                            sql,
                                            position,
                                        )?;
                                    } else {
                                        write_error(
                                            socket,
                                            "ERROR",
                                            sqlstate(&error),
                                            &error.to_string(),
                                        )?
                                    }
                                }
                            }
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        if let Err((state, message)) = session_query {
                            extended.session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        let catalog = crate::pg_catalog::CatalogQuery::parse_session(
                            sql,
                            context.as_ref(),
                            &extended.session,
                        );
                        let temporal_diagnostics =
                            crate::pg_result::time_precision_diagnostics(sql);
                        let parsed = if let Err(error) = &temporal_diagnostics {
                            Err(error.clone())
                        } else if let Err(error) = &catalog {
                            Err(error.clone())
                        } else if catalog.as_ref().is_ok_and(|query| query.is_some()) {
                            Ok((std::borrow::Cow::Borrowed(sql), Some("SELECT")))
                        } else {
                            crate::pg_name::adapt(sql, context.as_ref(), &mut extended.session)
                                .and_then(|sql| {
                                    crate::pg_sql::adapt_with_session(
                                        &sql,
                                        context.as_ref(),
                                        &extended.session,
                                    )
                                })
                                .and_then(|sql| {
                                    crate::pg_result::adapt_session_query(
                                        &sql,
                                        self.startup_epoch_micros,
                                    )
                                    .map(|s| s.into_owned())
                                })
                                .and_then(|sql| {
                                    crate::pg_result::command(&sql)
                                        .map(|command| (std::borrow::Cow::Owned(sql), command))
                                })
                        };
                        let original_sql = sql;
                        match parsed {
                            Ok((_, None)) => write_message(socket, b'I', &[])?,
                            Ok((sql, Some(command))) => {
                                for (tag, body) in temporal_diagnostics.as_ref().unwrap() {
                                    write_message(socket, *tag, body)?;
                                }
                                if let Err((state, message)) = extended
                                    .session
                                    .check_transaction_command(Some(command), context.as_ref())
                                {
                                    extended.session.record_error(context.as_ref());
                                    write_error(socket, "ERROR", state, &message)?;
                                    write_message(
                                        socket,
                                        b'Z',
                                        &[extended.session.transaction_status(context.as_ref())],
                                    )?;
                                    continue;
                                }
                                let failed_commit =
                                    extended.session.failed_commit(command, context.as_ref());
                                let (sql, command) = if failed_commit {
                                    (std::borrow::Cow::Borrowed("ROLLBACK"), "ROLLBACK")
                                } else {
                                    (sql, command)
                                };
                                if let Some(messages) = extended
                                    .session
                                    .repeated_begin(command, context.as_ref())
                                    .or_else(|| {
                                        extended.session.outside_end(command, context.as_ref())
                                    })
                                {
                                    for (tag, body) in messages {
                                        write_message(socket, tag, &body)?;
                                    }
                                    write_message(
                                        socket,
                                        b'Z',
                                        &[extended.session.transaction_status(context.as_ref())],
                                    )?;
                                    continue;
                                }
                                if command == "INSERT" {
                                    if let Err((state, message)) = crate::pg_extended::conflict_plan(
                                        &sql,
                                        context.as_ref(),
                                        true,
                                    ) {
                                        extended.session.record_error(context.as_ref());
                                        write_error(socket, "ERROR", state, &message)?;
                                        write_message(
                                            socket,
                                            b'Z',
                                            &[extended
                                                .session
                                                .transaction_status(context.as_ref())],
                                        )?;
                                        continue;
                                    }
                                }
                                let utility_notices = if command == "DROP TABLE" {
                                    crate::pg_name::drop_if_exists_notices(
                                        original_sql,
                                        context.as_ref(),
                                    )
                                } else {
                                    vec![]
                                };
                                let execution = self.with_query(pid, |context| {
                                    if let Some(catalog) =
                                        catalog.as_ref().ok().and_then(|query| query.as_ref())
                                    {
                                        return catalog
                                            .execute(context.as_ref(), &self.catalog_cancel(pid))
                                            .map(|result| vec![result]);
                                    }
                                    context.execute_query(&sql, false, &CancellationToken::new())
                                })?;
                                match execution {
                                    Ok(results) => {
                                        for (tag, body) in &utility_notices {
                                            write_message(socket, *tag, body)?;
                                        }
                                        extended
                                            .session
                                            .record_success(Some(command), context.as_ref());
                                        let started = std::time::Instant::now();
                                        let response = if results.len() == 1 {
                                            crate::pg_result::write_result(
                                                socket,
                                                &results[0],
                                                command,
                                                crate::pg_result::interval_style(
                                                    &results[0],
                                                    context.as_ref(),
                                                )
                                                .map_err(io::Error::other)?,
                                            )
                                        } else {
                                            write_error(
                                                socket,
                                                "ERROR",
                                                "0A000",
                                                "unsupported result multiplicity",
                                            )
                                        };
                                        for result in &results {
                                            if let Some(lifecycle) = &result.response_lifecycle {
                                                lifecycle.add_write_duration(started.elapsed());
                                                lifecycle.finish();
                                            }
                                        }
                                        if let Err(error) = response {
                                            if error.kind() == io::ErrorKind::InvalidData {
                                                write_error(
                                                    socket,
                                                    "ERROR",
                                                    crate::pg_result::encoding_sqlstate(&error),
                                                    &error.to_string(),
                                                )?;
                                            } else {
                                                return Err(error);
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        if matches!(sqlstate(&error), "42703" | "42P01")
                                            && let Some(query) =
                                                catalog.as_ref().ok().and_then(|q| q.as_ref())
                                            && query.describes_identity_lookup_error()
                                        {
                                            let m = query.metadata();
                                            let result = crate::conn::QueryResult {
                                                columns: m.columns,
                                                native_types: m.native_types,
                                                catalog_column_origins: m.catalog_column_origins,
                                                ..Default::default()
                                            };
                                            let messages = crate::pg_result::encode_formats(
                                                &result,
                                                command,
                                                &[],
                                            )
                                            .map_err(io::Error::other)?;
                                            write_message(socket, messages[0].0, &messages[0].1)?;
                                        }
                                        extended.session.record_error(context.as_ref());
                                        if let Some(hint) = temporal_error_hint(&error) {
                                            write_function_error(
                                                socket,
                                                sqlstate(&error),
                                                &error.to_string(),
                                                None,
                                                Some(hint),
                                            )?;
                                        } else if let Some(detail) = temporal_error_detail(&error) {
                                            write_error_detail(
                                                socket,
                                                sqlstate(&error),
                                                &error.to_string(),
                                                detail,
                                            )?;
                                        } else if let crate::conn::ConnError::PgFunction(function) =
                                            &error
                                        {
                                            let position = function.position.and_then(|offset| {
                                                original_sql
                                                    .get(..offset)
                                                    .map(|prefix| prefix.chars().count() + 1)
                                            });
                                            write_function_error_with_severity(
                                                socket,
                                                "ERROR",
                                                function.state,
                                                &function.message,
                                                position,
                                                function.hint,
                                                function.detail,
                                            )?;
                                        } else if matches!(
                                            &error,
                                            crate::conn::ConnError::PgArray(_)
                                        ) {
                                            let position = match &error {
                                                crate::conn::ConnError::PgArray(array) => {
                                                    array.position.and_then(|offset| {
                                                        original_sql.get(..offset).map(|prefix| {
                                                            prefix.chars().count() + 1
                                                        })
                                                    })
                                                }
                                                _ => None,
                                            };
                                            write_sql_error(
                                                socket,
                                                sqlstate(&error),
                                                &error.to_string(),
                                                original_sql,
                                                position,
                                            )?;
                                        } else {
                                            write_error(
                                                socket,
                                                "ERROR",
                                                sqlstate(&error),
                                                &error.to_string(),
                                            )?;
                                        }
                                    }
                                }
                                context.finish_protocol_response(Duration::ZERO);
                            }
                            Err((state, message)) => {
                                extended.session.record_error(context.as_ref());
                                if let Some(detail) = extended.session.error_detail {
                                    write_function_error_with_severity(
                                        socket,
                                        "ERROR",
                                        state,
                                        &message,
                                        extended.session.relation_error_position,
                                        extended.session.function_error_hint,
                                        Some(detail),
                                    )?;
                                } else if let Some(hint) = extended.session.function_error_hint {
                                    write_function_error(
                                        socket,
                                        state,
                                        &message,
                                        extended.session.relation_error_position,
                                        Some(hint),
                                    )?;
                                } else {
                                    write_sql_error(
                                        socket,
                                        state,
                                        &message,
                                        sql,
                                        extended.session.relation_error_position,
                                    )?;
                                }
                            }
                        }
                    } else {
                        write_error(
                            socket,
                            "ERROR",
                            "08P01",
                            "Query must contain one UTF-8 terminated string",
                        )?;
                    }
                    write_message(
                        socket,
                        b'Z',
                        &[extended.session.transaction_status(context.as_ref())],
                    )?;
                    continue;
                }
                // Extended-query codecs are installed by subsequent tasks.
                write_error(
                    socket,
                    "ERROR",
                    "0A000",
                    "PostgreSQL command is not supported in this phase",
                )?;
                if tag == b'Q' || tag == b'S' {
                    write_message(
                        socket,
                        b'Z',
                        if context.in_transaction() { b"T" } else { b"I" },
                    )?;
                }
            }
        })();
        {
            // A rejected wrapped identity must not unregister its live owner.
            let mut registry = self.active.lock().unwrap();
            if registry
                .get(&pid)
                .is_some_and(|entry| entry.connection_id == id)
            {
                registry.remove(&pid);
            }
        }
        let _ = context.close();
        result.map(|_| ())
    }
    pub(crate) fn cancel(&self, pid: u32, key: &[u8]) {
        let active = self.active.lock().unwrap();
        if let Some(entry) = active.get(&pid) {
            if key.len() == cancel_key_length(entry.protocol_version)
                && key.len() == entry.key.len()
                && key
                    .iter()
                    .zip(&entry.key)
                    .fold(0u8, |diff, (a, b)| diff | (a ^ b))
                    == 0
                && entry.executing
            {
                entry.catalog_cancel.cancel();
                entry.context.cancel();
            }
        }
    }
    /// A simple Query owns one implicit transaction across its ordinary DML.
    /// Parse the complete input first, using parser-owned statement text so
    /// semicolons in literals/comments never become protocol boundaries.
    fn query_block(
        &self,
        socket: &mut PgTransport,
        pid: u32,
        sql: &str,
        session: &mut crate::pg_session::PgSession,
    ) -> io::Result<bool> {
        use astersql_parser_ast as ast;
        if !sql.contains(';') {
            return Ok(false);
        }
        let Ok((statements, _)) =
            astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL).ParseSQL(sql, &[])
        else {
            // The existing single-query path owns syntax diagnostics, and
            // parses the full input before executing any statement.
            return Ok(false);
        };
        if statements.len() < 2 {
            return Ok(false);
        }
        if !statements.iter().all(|statement| {
            let node = statement.as_any();
            node.is::<ast::SelectStmt>()
                || node.is::<ast::SetOprStmt>()
                || node.is::<ast::InsertStmt>()
                || node.is::<ast::UpdateStmt>()
                || node.is::<ast::DeleteStmt>()
        }) {
            // Transaction-control, DDL and COPY mixtures retain their existing
            // unsupported boundary; they must not implicitly commit a prefix.
            return Ok(false);
        }
        self.with_query(pid, |context| {
            if let Err((state, message)) = session.check_transaction_command(None, context.as_ref())
            {
                write_error(socket, "ERROR", state, &message)?;
                write_message(
                    socket,
                    b'Z',
                    &[session.transaction_status(context.as_ref())],
                )?;
                return Ok(true);
            }
            let implicit = !context.in_transaction();
            // Also roll back on transport/encoding failures. Only the Query's
            // own implicit block may be ended here; explicit blocks retain E.
            struct Block<'a> {
                context: &'a dyn TiDBContext,
                rollback: bool,
            }
            impl Drop for Block<'_> {
                fn drop(&mut self) {
                    if self.rollback {
                        if self
                            .context
                            .execute_query("ROLLBACK", false, &CancellationToken::new())
                            .is_err()
                        {
                            eprintln!("PostgreSQL Query block cleanup rollback failed");
                        }
                    }
                }
            }
            let mut block = Block {
                context: context.as_ref(),
                rollback: implicit,
            };
            let execute = |sql: &str| context.execute_query(sql, false, &CancellationToken::new());
            if implicit {
                if let Err(error) = execute("BEGIN") {
                    write_error(socket, "ERROR", sqlstate(&error), &error.to_string())?;
                    drop(block);
                    write_message(
                        socket,
                        b'Z',
                        &[session.transaction_status(context.as_ref())],
                    )?;
                    return Ok(true);
                }
            }
            let mut failed = false;
            for statement in statements {
                let original = statement.Text();
                let result = (|| {
                    let source = crate::pg_sql::query_statement_text(&original)?;
                    let sql = crate::pg_name::adapt(source, context.as_ref(), session)?;
                    let sql = crate::pg_sql::adapt_with_session(&sql, context.as_ref(), session)?;
                    let sql =
                        crate::pg_result::adapt_session_query(&sql, self.startup_epoch_micros)?;
                    let command = crate::pg_result::command(&sql)?
                        .ok_or(("XX000", "missing statement command".into()))?;
                    if command == "INSERT" {
                        crate::pg_extended::conflict_plan(&sql, context.as_ref(), true)?;
                    }
                    let results =
                        execute(&sql).map_err(|error| (sqlstate(&error), error.to_string()))?;
                    if results.len() != 1 {
                        return Err(("0A000", "unsupported result multiplicity".into()));
                    }
                    let result = &results[0];
                    let style = crate::pg_result::interval_style(result, context.as_ref())
                        .map_err(|error| (sqlstate(&error), error.to_string()))?;
                    let messages =
                        crate::pg_result::encode_formats_interval(result, command, &[], style);
                    if messages.is_err() {
                        if let Some(lifecycle) = &result.response_lifecycle {
                            lifecycle.finish();
                        }
                    }
                    messages
                        .map(|messages| (messages, result.response_lifecycle.clone()))
                        .map_err(|error| {
                            (
                                crate::pg_result::encoding_sqlstate(&error),
                                error.to_string(),
                            )
                        })
                })();
                match result {
                    Ok((messages, lifecycle)) => {
                        let started = std::time::Instant::now();
                        let response = messages
                            .iter()
                            .try_for_each(|(tag, body)| write_message(socket, *tag, body));
                        if let Some(lifecycle) = lifecycle {
                            lifecycle.add_write_duration(started.elapsed());
                            lifecycle.finish();
                        }
                        response?;
                    }
                    Err((state, message)) => {
                        session.record_error(context.as_ref());
                        write_sql_error(socket, state, &message, &original, None)?;
                        failed = true;
                        break;
                    }
                }
            }
            if implicit {
                let end = if failed { "ROLLBACK" } else { "COMMIT" };
                match execute(end) {
                    Ok(_) => {
                        block.rollback = false;
                        session.record_success(Some(end), context.as_ref());
                    }
                    Err(error) => {
                        session.record_error(context.as_ref());
                        write_error(socket, "ERROR", sqlstate(&error), &error.to_string())?;
                        // Do not report a reusable session after a transaction
                        // boundary failure; Drop still attempts rollback.
                        return Err(io::Error::other(
                            "could not finish PostgreSQL Query transaction",
                        ));
                    }
                }
            }
            drop(block);
            write_message(
                socket,
                b'Z',
                &[session.transaction_status(context.as_ref())],
            )?;
            Ok(true)
        })?
    }

    fn catalog_cancel(&self, pid: u32) -> Arc<CancellationToken> {
        self.active.lock().unwrap()[&pid].catalog_cancel.clone()
    }
    /// Runs a command under the same registry lock used by cancellation, so
    /// stale/idle CancelRequests cannot be carried into the next command.
    pub(crate) fn with_query<T>(
        &self,
        pid: u32,
        execute: impl FnOnce(&Arc<dyn TiDBContext>) -> T,
    ) -> io::Result<T> {
        let context = {
            let mut active = self.active.lock().unwrap();
            let entry = active
                .get_mut(&pid)
                .ok_or_else(|| invalid("unknown backend"))?;
            if entry.executing {
                return Err(invalid("backend already has an active command"));
            }
            entry.catalog_cancel = Arc::new(CancellationToken::new());
            entry.executing = true;
            entry.context.clone()
        };
        struct Completion<'a> {
            service: &'a PgService,
            pid: u32,
        }
        impl Drop for Completion<'_> {
            fn drop(&mut self) {
                if let Some(entry) = self.service.active.lock().unwrap().get_mut(&self.pid) {
                    entry.executing = false;
                    entry.context.finish_query_cancellation();
                }
            }
        }
        let _completion = Completion { service: self, pid };
        Ok(execute(&context))
    }
}
pub(crate) fn scram_exchange(
    socket: &mut (impl Read + Write),
    context: &dyn TiDBContext,
    user: &str,
    peer_host: &str,
) -> io::Result<Option<(String, VerifiedScramIdentity)>> {
    fn failure(socket: &mut impl Write) -> io::Result<Option<(String, VerifiedScramIdentity)>> {
        write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
        Ok(None)
    }
    let mut mechanisms = MECHANISM.as_bytes().to_vec();
    mechanisms.extend_from_slice(b"\0\0");
    write_authentication(socket, 10, &mechanisms)?;

    // The two phases each consume one response and share the same byte budget.
    let mut remaining = MAX_SCRAM_WIRE_BYTES;
    let initial = read_sasl_response(socket, &mut remaining)?;
    let first = ClientFirst::parse_initial(&initial)
        .ok_or_else(|| invalid("invalid SASL initial response"))?;
    let mut suffix = [0; 18];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut suffix)
        .map_err(|_| invalid("secure random unavailable"))?;
    let pending = match context.pg_scram_credentials(user, peer_host) {
        Ok(credentials) => first.challenge(credentials, &suffix),
        Err(_) => first
            .challenge_unavailable(user, &suffix)
            .map_err(|_| invalid("secure random unavailable"))?,
    };
    write_authentication(socket, 11, pending.server_first().as_bytes())?;

    let response = read_sasl_response(socket, &mut remaining)?;
    match pending.verify_final(&response) {
        Ok(verified) => Ok(Some(verified)),
        Err(FinalError::Invalid) => Err(invalid("invalid SCRAM final response")),
        Err(FinalError::InvalidPassword) => failure(socket),
    }
}

fn read_sasl_response(socket: &mut impl Read, remaining: &mut usize) -> io::Result<Vec<u8>> {
    let (_, body) =
        read_message_with_wire_limit(socket, FrontendPhase::Sasl, *remaining, |size| {
            vec![0; size]
        })?;
    *remaining -= body.len() + 5;
    Ok(body)
}

fn write_authentication(socket: &mut impl Write, code: u32, data: &[u8]) -> io::Result<()> {
    let mut body = code.to_be_bytes().to_vec();
    body.extend_from_slice(data);
    write_message(socket, b'R', &body)
}

// Only in-module, static diagnostics may cross the wire as protocol errors.
#[derive(Debug)]
struct PgProtocolError(&'static str);

impl std::fmt::Display for PgProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PgProtocolError {}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, PgProtocolError(message))
}
fn read_initial(socket: &mut PgTransport) -> io::Result<Vec<u8>> {
    let mut header = [0; 8];
    socket.read_exact(&mut header[..4])?;
    let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
    if !(header.len()..=MAX_STARTUP_LENGTH).contains(&len) {
        return Err(invalid("invalid startup length"));
    }
    socket.read_exact(&mut header[4..])?;
    let code = u32::from_be_bytes(header[4..].try_into().unwrap());
    if matches!(code, SSL_REQUEST | GSS_REQUEST) && len != header.len() {
        return Err(invalid("invalid encryption request length"));
    }
    let mut packet = vec![0; len];
    packet[..header.len()].copy_from_slice(&header);
    socket.read_exact(&mut packet[header.len()..])?;
    Ok(packet)
}
pub(crate) fn read_message(
    socket: &mut impl Read,
    phase: FrontendPhase,
) -> io::Result<(u8, Vec<u8>)> {
    read_message_with_buffer(socket, phase, |size| vec![0; size])
}

pub(crate) fn read_message_with_buffer(
    socket: &mut impl Read,
    phase: FrontendPhase,
    allocate_body: impl FnOnce(usize) -> Vec<u8>,
) -> io::Result<(u8, Vec<u8>)> {
    read_message_with_wire_limit(socket, phase, usize::MAX, allocate_body)
}

fn read_message_with_wire_limit(
    socket: &mut impl Read,
    phase: FrontendPhase,
    max_wire_bytes: usize,
    allocate_body: impl FnOnce(usize) -> Vec<u8>,
) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    let budget_error = || invalid("SASL exchange byte budget exceeded");
    let max_body = max_wire_bytes
        .checked_sub(header.len())
        .ok_or_else(budget_error)?;
    socket.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
    if !(4..=MAX_MESSAGE).contains(&len) {
        return Err(invalid("invalid message length"));
    }
    let body_len = len - 4;
    if body_len > max_body {
        return Err(budget_error());
    }
    let mut body = allocate_body(body_len);
    socket.read_exact(&mut body)?;
    let tag = header[0];
    match (phase, tag) {
        (FrontendPhase::Sasl, b'p') => {}
        (FrontendPhase::Sasl, _) => {
            return Err(invalid("expected SASL response during authentication"));
        }
        (FrontendPhase::Ready, b'p') => {
            return Err(invalid("unexpected authentication response after startup"));
        }
        (FrontendPhase::Ready, _) => {}
    }
    Ok((tag, body))
}
pub(crate) fn write_message(socket: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    let mut header = [tag; 5];
    header[1..].copy_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    socket.write_all(&header)?;
    socket.write_all(body)?;
    socket.flush()
}
pub(crate) fn write_error(
    socket: &mut impl Write,
    severity: &str,
    state: &str,
    message: &str,
) -> io::Result<()> {
    write_error_position(socket, severity, state, message, None)
}

pub(crate) fn write_connection_failure(
    socket: &mut impl Write,
    error: &io::Error,
) -> io::Result<()> {
    let message = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<PgProtocolError>())
        .map_or("PostgreSQL connection failed", |error| error.0);
    write_error(socket, "FATAL", "08P01", message)
}

/// Relation resolution supplies its original character cursor; syntax errors
/// otherwise use the formal parser's quote/EOF cursor. Never locate errors in
/// adapted SQL or infer a position from an engine message.
pub(crate) fn write_sql_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    original_sql: &str,
    relation_position: Option<usize>,
) -> io::Result<()> {
    let position = if relation_position.is_some() {
        relation_position
    } else if matches!(state, "42P18" | "42P02") {
        struct Location {
            offset: Option<usize>,
            parameter: bool,
        }
        impl astersql_parser_ast::Visitor for Location {
            fn enter(&mut self, node: &dyn astersql_parser_ast::Node) -> bool {
                if let Some(expr) = node
                    .as_any()
                    .downcast_ref::<astersql_parser_ast::ExprNode>()
                {
                    let matches = if self.parameter {
                        matches!(expr.Kind, astersql_parser_ast::ExprKind::ParamMarker { .. })
                    } else {
                        matches!(&expr.Kind, astersql_parser_ast::ExprKind::Array { Elements, .. } if Elements.is_empty())
                    };
                    if matches && self.offset.is_none() {
                        self.offset = Some(expr.OriginTextPosition as usize);
                    }
                }
                false
            }
            fn leave(&mut self, _: &dyn astersql_parser_ast::Node) -> bool {
                true
            }
        }
        let mut location = Location {
            offset: None,
            parameter: state == "42P02",
        };
        if let Ok((statements, _)) =
            astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL)
                .ParseSQL(original_sql, &[])
        {
            for statement in statements {
                statement.accept(&mut location);
            }
        }
        location
            .offset
            .and_then(|offset| original_sql.get(..offset))
            .map(|prefix| prefix.chars().count() + 1)
    } else if state == "42601" {
        let mut parser =
            astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL);
        if parser.ParseSQL(original_sql, &[]).is_err() {
            parser.PostgreSQLSyntaxErrorPosition()
        } else {
            None
        }
    } else if state == "0A000"
        && message == "PostgreSQL DELETE USING is unsupported by the shared executor"
    {
        let mut parser =
            astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL);
        parser
            .ParseSQL(original_sql, &[])
            .ok()
            .and_then(|(statements, _)| {
                statements.first().and_then(|statement| {
                    statement
                        .as_any()
                        .downcast_ref::<astersql_parser_ast::DeleteStmt>()
                        .and_then(|delete| delete.UsingOffset.map(|offset| offset + 1))
                })
            })
    } else {
        None
    };
    write_error_position(socket, "ERROR", state, message, position)
}

fn write_error_position(
    socket: &mut impl Write,
    severity: &str,
    state: &str,
    message: &str,
    position: Option<usize>,
) -> io::Result<()> {
    write_function_error_with_severity(socket, severity, state, message, position, None, None)
}

pub(crate) fn write_function_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    position: Option<usize>,
    hint: Option<&str>,
) -> io::Result<()> {
    write_function_error_with_severity(socket, "ERROR", state, message, position, hint, None)
}
/// Interval template hints come from a typed engine diagnostic.
pub(crate) fn temporal_error_hint(error: &crate::conn::ConnError) -> Option<&'static str> {
    match error {
        crate::conn::ConnError::PgTemporal(
            astersql_types::pg_temporal::PgTemporalError::IntervalFormat,
        ) => Some("Intervals are not tied to specific calendar dates."),
        _ => None,
    }
}

/// Detail comes from a typed engine diagnostic, never from SQL text or message matching.
pub(crate) fn temporal_error_detail(error: &crate::conn::ConnError) -> Option<&'static str> {
    match error {
        crate::conn::ConnError::PgTemporal(
            astersql_types::pg_temporal::PgTemporalError::IntervalWeek,
        ) => Some("Months usually have fractional weeks."),
        _ => None,
    }
}

pub(crate) fn write_error_detail(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    detail: &str,
) -> io::Result<()> {
    write_function_error_with_severity(socket, "ERROR", state, message, None, None, Some(detail))
}

pub(crate) fn write_function_error_with_severity(
    socket: &mut impl Write,
    severity: &str,
    state: &str,
    message: &str,
    position: Option<usize>,
    hint: Option<&str>,
    detail: Option<&str>,
) -> io::Result<()> {
    let mut body = Vec::new();
    for (tag, text) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', state),
        (b'M', message),
    ] {
        body.push(tag);
        body.extend(text.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    if let Some(detail) = detail {
        body.push(b'D');
        body.extend(detail.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    if let Some(hint) = hint {
        body.push(b'H');
        body.extend(hint.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    if let Some(position) = position {
        body.push(b'P');
        body.extend_from_slice(position.to_string().as_bytes());
        body.push(0);
    }
    body.push(0);
    write_message(socket, b'E', &body)
}

/// Map known canonical engine errors at the PG boundary. Unknown errors retain
/// XX000; a SQLSTATE or arbitrary SQL text embedded in a message is not trusted.
pub(crate) fn sqlstate(error: &crate::conn::ConnError) -> &'static str {
    use crate::conn::ConnError;
    match error {
        ConnError::PgInt4(error) => error.sqlstate(),
        ConnError::PgBool(error) => error.sqlstate(),
        ConnError::PgNumeric(error) => error.sqlstate(),
        ConnError::PgTemporal(error) => error.sqlstate(),
        ConnError::PgUuid(error) => error.sqlstate(),
        ConnError::PgJson(error) => error.sqlstate(),
        ConnError::PgFloat4(error) => error.sqlstate(),
        ConnError::PgFloat8(error) => error.sqlstate(),
        ConnError::PgText(error) => error.sqlstate(),
        ConnError::PgArray(error) => error.state,
        ConnError::PgFunction(error) => error.state,
        ConnError::AccessDenied { .. } => "28000",
        ConnError::UnsupportedCommand(_) => "0A000",
        ConnError::ServerShutdown => "57P01",
        ConnError::MalformedPacket(_) | ConnError::UnsupportedProtocol => "08P01",
        ConnError::Session(message) => {
            if message == "PostgreSQL ESCAPE expression evaluation is unsupported"
                || message == "DML RETURNING is unsupported by the PostgreSQL listener"
                || message.starts_with("PostgreSQL RETURNING ")
                // Session evaluation adds context around the formal factory error.
                || (message.contains("builtin function '")
                    && message.ends_with("' is registered but its complete implementation is not linked"))
            {
                "0A000"
            } else if message == "PG catalog row limit exceeded (16384 rows)"
                || message == "PG catalog join work limit exceeded (100000 comparisons)"
            {
                "54000"
            } else if message == "PG oid conversion out of range"
                || message == "PG object ID exceeds the supported OID range"
            {
                "22003"
            } else if message == "invalid PG oid input" || message == "invalid PG regclass name" {
                "22P02"
            } else if message == "ambiguous PG index relation name" {
                "42725"
            } else if message == "frame offset must not be null" {
                "22004"
            } else if message == "frame offset must not be negative" {
                "22013"
            } else if message
                == "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column"
                || message == "GROUPS mode requires an ORDER BY clause"
            {
                "42601"
            } else if message == "numeric RANGE requires a numeric ORDER BY key" {
                "0A000"
            } else if message == "invalid window frame bounds" {
                "42601"
            } else if message == "no unique constraint matching PostgreSQL ON CONFLICT target" {
                "42704"
            } else if message.starts_with("[kv:1062]") || message.starts_with("Duplicate entry ") {
                "23505"
            } else if message == "PostgreSQL int2not requires a smallint argument"
                || message == "PostgreSQL int4not requires an integer argument"
                || message == "PostgreSQL int8not requires a bigint argument"
            {
                "42883"
            } else if message.starts_with("function ") && message.ends_with(" does not exist") {
                "42883"
            } else if message
                .rsplit_once("unsupported scalar function ")
                .is_some_and(|(_, name)| {
                    // The relational evaluator also owns kernels outside this table.
                    // Only a completely absent name qualifies as undefined_function.
                    astersql_expression::formal_registry::resolve_function_class(
                        name,
                        astersql_parser_ast::SqlDialect::PostgreSQL,
                    )
                    .is_none()
                })
            {
                "42883"
            } else if message.starts_with("Unknown column ") {
                "42703"
            } else if message.starts_with("Table ") && message.ends_with(" doesn't exist") {
                "42P01"
            } else if message.starts_with("Unknown database ") {
                "3D000"
            } else if message.contains("[executor:1317]")
                || message == "Query execution was interrupted"
            {
                "57014"
            } else {
                "XX000"
            }
        }
        _ => "XX000",
    }
}
