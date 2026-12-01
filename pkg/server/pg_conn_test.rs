// Copyright 2026 AsterSQL.
use crate::conn::{AuthIdentity, AuthRequest, SessionDriver, TlsState};
use crate::pg_conn::{
    FrontendPhase, PgService, read_message, read_message_with_buffer, scram_exchange,
    write_connection_failure,
};
use crate::pg_scram::{ClientFirst, FinalError, MECHANISM};
use crate::pg_tls_test::{
    CertificateDirectory, ObservedConnectionDomain, ObservedDriver, client_config, listener_config,
    start_server_with_runtime, tls_connect,
};
use crate::runtime::{BootstrapAuthMode, CanonicalConnectionDomain, ConcreteSessionDriver};
use astersql_privilege_privileges::{PgScramCredentials, PgScramVerifier};
use aws_lc_rs::{digest, hmac, pbkdf2};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::io::{self, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn message(s: &mut impl Read) -> (u8, Vec<u8>) {
    let mut h = [0; 5];
    s.read_exact(&mut h).unwrap();
    let len = u32::from_be_bytes(h[1..].try_into().unwrap()) as usize;
    assert!((4..10000).contains(&len));
    let mut body = vec![0; len - 4];
    s.read_exact(&mut body).unwrap();
    (h[0], body)
}
fn send(s: &mut impl Write, tag: u8, body: &[u8]) {
    s.write_all(&[tag]).unwrap();
    s.write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    s.write_all(body).unwrap();
    s.flush().unwrap();
}

#[test]
fn pg15_scram_frames_production_reader_checks_length_before_body() {
    const LIMIT: u32 = 1 << 20;
    for length in [0, 3, LIMIT + 1] {
        let mut header = [b'p', 0, 0, 0, 0];
        header[1..].copy_from_slice(&length.to_be_bytes());
        let mut reader = header.as_slice().chain(io::repeat(0).take(1));
        let error = read_message_with_buffer(&mut reader, FrontendPhase::Sasl, |_| {
            panic!("invalid length must not allocate a body")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "invalid message length");
        assert_eq!(reader.into_inner().1.limit(), 1, "body was read");
    }
    for length in [4, LIMIT - 1, LIMIT] {
        let mut header = [b'p', 0, 0, 0, 0];
        header[1..].copy_from_slice(&length.to_be_bytes());
        let mut reader = header
            .as_slice()
            .chain(io::repeat(0).take(u64::from(length - 4)));
        let (tag, body) = read_message(&mut reader, FrontendPhase::Sasl).unwrap();
        assert_eq!(tag, b'p');
        assert_eq!(body.len(), (length - 4) as usize);
    }
    for mut reader in [&b"p\0\0"[..], &b"p\0\0\0\x06x"[..]] {
        let error = read_message(&mut reader, FrontendPhase::Sasl).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}

#[derive(Default)]
struct MemoryExchange {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
}

impl Read for MemoryExchange {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.input.read(buffer)
    }
}

impl Write for MemoryExchange {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.output.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn pg15_scram_frames_auth_exchange_stops_before_session_handoff() {
    let (domain, admin) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let user = "pg15_memory_guard";
    import_scram_user(&admin, user);
    let driver = ConcreteSessionDriver::new_for_test(domain, BootstrapAuthMode::SecureUnsupported);
    let tls = TlsState {
        version: 0x0304,
        cipher_suite: 0x1301,
    };
    for (id, after_first) in [(41, false), (42, true)] {
        let context = driver
            .open_ctx_with_dialect(
                id,
                0,
                45,
                "",
                Some(&tls),
                astersql_parser_ast::SqlDialect::PostgreSQL,
            )
            .unwrap();
        let mut input = Vec::new();
        if after_first {
            scram_initial(&mut input, "SCRAM-SHA-256", "n,,n=,r=fixture");
        }
        send(&mut input, b'S', b"");
        let mut wire = MemoryExchange {
            input: Cursor::new(input),
            ..Default::default()
        };
        let error = scram_exchange(&mut wire, context.as_ref(), user, "127.0.0.1")
            .err()
            .expect("out-of-order input must terminate authentication");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        write_connection_failure(&mut wire, &error).unwrap();
        let mut output = wire.output.as_slice();
        scram_auth_message(&mut output, 10);
        if after_first {
            scram_auth_message(&mut output, 11);
        }
        assert_terminal_protocol_error(output, b"Mexpected SASL response during authentication");
        assert_eq!(context.user_identity().unwrap(), "");
        assert_eq!(context.last_statement(), "");
        context.close().unwrap();
    }
    admin.execute("DROP USER 'pg15_memory_guard'@'%'").unwrap();
}

#[test]
fn pg15_scram_frames_ready_reader_stops_before_sql_dispatch() {
    // A second authentication response is separate from the startup messages
    // already emitted by the time the ready reader runs.
    let mut input = &b"p\0\0\0\x04Q\0\0\0\x0dSELECT 1\0"[..];
    let error = read_message(&mut input, FrontendPhase::Ready).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        input, b"Q\0\0\0\x0dSELECT 1\0",
        "queued query must stay unread"
    );
    let mut output = Vec::new();
    write_connection_failure(&mut output, &error).unwrap();
    assert_terminal_protocol_error(
        &output,
        b"Munexpected authentication response after startup",
    );
}

fn assert_terminal_protocol_error(mut output: &[u8], expected: &[u8]) {
    let (tag, body) = message(&mut output);
    assert_eq!(tag, b'E');
    for field in [b"SFATAL".as_slice(), b"C08P01", expected] {
        assert!(body.split(|byte| *byte == 0).any(|value| value == field));
    }
    assert!(
        output.is_empty(),
        "terminal error must be the last response"
    );
}

fn startup(addr: std::net::SocketAddr, user: &str, version: u32) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut body = version.to_be_bytes().to_vec();
    body.extend_from_slice(format!("user\0{user}\0client_encoding\0UTF8\0\0").as_bytes());
    s.write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    s.write_all(&body).unwrap();
    s
}
#[test]
fn startup_auth_roundtrip() {
    let (domain, native) =
        astersql_session::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    // The namespace startup contract requires a real database identity even
    // when authentication itself uses an unbootstrapped fixture.
    native.execute("CREATE DATABASE test").unwrap();
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let service = PgService::start(
        listener,
        driver,
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut s = startup(addr, "root", 196610);
    assert_eq!(message(&mut s), (b'R', 0u32.to_be_bytes().to_vec()));
    let key = loop {
        let (tag, body) = message(&mut s);
        if tag == b'K' {
            break body;
        }
        assert_eq!(tag, b'S');
    };
    assert_eq!(key.len(), 36);
    assert_eq!(message(&mut s), (b'Z', b"I".to_vec()));
    let mut bad = startup(addr, "intruder", 196610);
    assert_unavailable_scram_account(&mut bad);
    let mut old = startup(addr, "root", 196609);
    let e = message(&mut old);
    assert_eq!(e.0, b'E');
    assert!(e.1.windows(5).any(|w| w == b"0A000"));
    send(&mut s, b'X', b"");
    let mut eof = [0];
    assert_eq!(s.read(&mut eof).unwrap(), 0);
    service.close();
}

#[test]
fn pg15_scram_exchange() {
    let (domain, admin) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let mut pg_admin = astersql_session::runtime::ConcreteSession::new_with_dialect(
        domain.clone(),
        astersql_parser_ast::SqlDialect::PostgreSQL,
    );
    pg_admin.SetAuthenticatedUser("root".into(), true);
    pg_admin
        .execute("CREATE DATABASE pg12_exchange_db")
        .unwrap();
    import_scram_user(&admin, "pg12_exchange");
    let certificates = CertificateDirectory::self_signed();
    let certificate = certificates.0.join("cert.pem");
    let client = client_config(&certificate);
    let config = listener_config(&certificate, &certificates.0.join("key.pem"));
    let driver = Arc::new(ObservedDriver::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::SecureUnsupported,
    )));
    let ids = Arc::new(ObservedConnectionDomain::new(Arc::new(
        CanonicalConnectionDomain::new(domain.clone()),
    )));
    let server = start_server_with_runtime(config, driver.clone(), ids.clone());
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);

    let start = |version: u32, database: &str| {
        let mut socket = tls_connect(addr, &client);
        let mut packet = version.to_be_bytes().to_vec();
        packet
            .extend_from_slice(format!("user\0pg12_exchange\0database\0{database}\0\0").as_bytes());
        socket
            .write_all(&((packet.len() + 4) as u32).to_be_bytes())
            .unwrap();
        socket.write_all(&packet).unwrap();
        socket.flush().unwrap();
        assert_eq!(scram_auth_message(&mut socket, 10), b"SCRAM-SHA-256\0\0");
        assert_eq!(service.resource_counts().0, 0);
        assert_eq!(driver.latest_context().last_statement(), "");
        socket
    };
    let await_idle = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.resource_counts().1 != 0 || ids.allocated_count() != 0 {
            assert!(Instant::now() < deadline, "connection cleanup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(service.resource_counts().0, 0);
        assert_eq!(driver.session_counts().2, 0);
    };
    let good_login = |version, key_len, binding| {
        let mut socket = start(version, "pg12_exchange_db");
        let (nonce, final_message, signature) =
            scram_client_proof(&mut socket, b"pencil", binding, "");
        send(&mut socket, b'p', final_message.as_bytes());
        assert!(
            scram_auth_message(&mut socket, 12) == signature.as_bytes(),
            "server signature must match the client's derivation"
        );
        assert!(scram_auth_message(&mut socket, 0).is_empty());
        let key = loop {
            let (tag, body) = message(&mut socket);
            if tag == b'K' {
                break body;
            }
            assert_eq!(tag, b'S');
        };
        assert_eq!(key.len(), key_len);
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        assert_eq!(service.resource_counts().0, 1);
        send(&mut socket, b'Q', b"SELECT 1\0");
        let (tag, row_description) = message(&mut socket);
        assert_eq!(tag, b'T');
        let name_end = row_description[2..].iter().position(|&b| b == 0).unwrap() + 2;
        assert_eq!(
            &row_description[name_end + 7..name_end + 11],
            &23u32.to_be_bytes()
        );
        assert_eq!(message(&mut socket), (b'D', b"\0\x01\0\0\0\x011".to_vec()));
        assert_eq!(message(&mut socket).0, b'C');
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        send(&mut socket, b'X', b"");
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        await_idle();
        nonce
    };
    let first_nonce = good_login(196608, 8, "n");

    let mut socket = start(196610, "pg12_missing_database");
    let context = driver.latest_context();
    let (_, final_message, _) = scram_client_proof(&mut socket, b"wrong password", "y", "");
    send(&mut socket, b'p', final_message.as_bytes());
    assert_scram_rejected(&mut socket, b"C28P01");
    assert_eq!(context.last_statement(), "");
    drop(context);
    await_idle();

    let commands: [(u8, &[u8]); 4] = [
        (b'Q', b"CREATE DATABASE pg12_never_created\0"),
        (b'P', b"s\0CREATE DATABASE pg12_never_created\0\0\0"),
        (b'B', b"p\0s\0\0\0\0\0\0\0"),
        (b'E', b"p\0\0\0\0\0"),
    ];
    for after_continue in [false, true] {
        for (tag, body) in commands {
            let mut socket = start(196610, "pg12_exchange_db");
            let context = driver.latest_context();
            if after_continue {
                scram_client_proof(&mut socket, b"pencil", "n", "");
                assert_eq!(service.resource_counts().0, 0);
            }
            send(&mut socket, tag, body);
            assert_scram_rejected(&mut socket, b"C08P01");
            assert_eq!(context.last_statement(), "");
            drop(context);
            await_idle();
        }
    }
    for mechanism in ["SCRAM-SHA-256-PLUS", "OAUTHBEARER", "GSSAPI", "unknown"] {
        let mut socket = start(196610, "pg12_exchange_db");
        scram_initial(&mut socket, mechanism, "n,,n=,r=client-nonce");
        assert_scram_rejected(&mut socket, b"C08P01");
        await_idle();
    }
    let mut socket = start(196610, "pg12_exchange_db");
    let (_, final_message, _) = scram_client_proof(&mut socket, b"pencil", "n", "");
    send(
        &mut socket,
        b'p',
        final_message.replacen("c=biws", "c=eSws", 1).as_bytes(),
    );
    assert_scram_rejected(&mut socket, b"C08P01");
    await_idle();

    let last_nonce = good_login(196610, 36, "y");
    assert!(
        first_nonce != last_nonce,
        "server nonce must change per connection"
    );
    assert_eq!(driver.session_counts(), (16, 16, 0));
    server.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);
    assert!(
        !domain
            .info_schema()
            .AllSchemas()
            .iter()
            .any(|db| db.name.lower == "pg12_never_created")
    );
    admin.execute("DROP USER 'pg12_exchange'@'%'").unwrap();
    pg_admin.execute("DROP DATABASE pg12_exchange_db").unwrap();
    let certificate_path = certificates.0.clone();
    drop(certificates);
    assert!(!certificate_path.exists());
}

struct ScramBudgetFixture {
    server: crate::pg_tls_test::RunningServer,
    service: Arc<PgService>,
    driver: Arc<ObservedDriver>,
    ids: Arc<ObservedConnectionDomain>,
    client: Arc<rustls::ClientConfig>,
    _certificates: CertificateDirectory,
    admin: astersql_session::runtime::ConcreteSession,
    pg_admin: astersql_session::runtime::ConcreteSession,
}

impl ScramBudgetFixture {
    fn start() -> Self {
        let (domain, admin) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
        let mut pg_admin = astersql_session::runtime::ConcreteSession::new_with_dialect(
            domain.clone(),
            astersql_parser_ast::SqlDialect::PostgreSQL,
        );
        pg_admin.SetAuthenticatedUser("root".into(), true);
        pg_admin.execute("CREATE DATABASE pg17_budget").unwrap();
        import_scram_user(&admin, "pg17_budget");
        for iterations in [0, 4095, 1_000_001] {
            assert!(
                admin.execute(&format!(
                    "CREATE USER 'pg17_rejected_{iterations}'@'%' IDENTIFIED WITH 'postgresql_scram_sha256' AS '{}' REQUIRE SSL",
                    RFC_SCRAM_VERIFIER.replacen("$4096:", &format!("${iterations}:"), 1)
                )).is_err(),
                "reject an out-of-policy verifier at import"
            );
        }
        for (user, iterations) in [("pg17_in_range", 4097), ("pg17_upper", 1_000_000)] {
            assert!(
                admin.execute(&format!(
                    "CREATE USER '{user}'@'%' IDENTIFIED WITH 'postgresql_scram_sha256' AS '{}' REQUIRE SSL",
                    RFC_SCRAM_VERIFIER.replacen("$4096:", &format!("${iterations}:"), 1)
                )).is_ok(),
                "accept a verifier within the iteration policy"
            );
        }
        let certificates = CertificateDirectory::self_signed();
        let cert = certificates.0.join("cert.pem");
        let client = client_config(&cert);
        let config = listener_config(&cert, &certificates.0.join("key.pem"));
        let driver = Arc::new(ObservedDriver::new(ConcreteSessionDriver::new_for_test(
            domain.clone(),
            BootstrapAuthMode::SecureUnsupported,
        )));
        let ids = Arc::new(ObservedConnectionDomain::new(Arc::new(
            CanonicalConnectionDomain::new(domain),
        )));
        let server = start_server_with_runtime(config, driver.clone(), ids.clone());
        let service = server.0.postgres_service_for_test();
        assert_eq!(service.resource_counts(), (0, 0, 0));
        assert_eq!(ids.allocated_count(), 0);
        Self {
            server,
            service,
            driver,
            ids,
            client,
            _certificates: certificates,
            admin,
            pg_admin,
        }
    }

    fn connect(&self, user: &str) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        scram_budget_connect(
            self.server.0.postgres_listener_addr().unwrap(),
            &self.client,
            user,
        )
    }

    fn await_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (active, sockets, _) = self.service.resource_counts();
            assert_eq!(active, 0);
            let (_, _, contexts) = self.driver.session_counts();
            if sockets == 0 && contexts == 0 && self.ids.allocated_count() == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "authentication resources were not released"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(&self) {
        self.await_idle();
        self.server.0.close();
        assert_eq!(self.service.resource_counts(), (0, 0, 0));
        let (opened, tls, retained) = self.driver.session_counts();
        assert_eq!((tls, retained), (opened, 0));
        assert_eq!(self.ids.allocated_count(), 0);
        assert!(
            self.pg_admin.execute("USE pg17_never_created").is_err(),
            "queued SQL must not create a database"
        );
    }
}

fn scram_budget_connect(
    address: std::net::SocketAddr,
    client: &Arc<rustls::ClientConfig>,
    user: &str,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut socket = tls_connect(address, client);
    let mut packet = 196610u32.to_be_bytes().to_vec();
    packet.extend_from_slice(format!("user\0{user}\0database\0pg17_budget\0\0").as_bytes());
    socket
        .write_all(&((packet.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&packet).unwrap();
    socket.flush().unwrap();
    assert_eq!(scram_auth_message(&mut socket, 10), b"SCRAM-SHA-256\0\0");
    socket
}

impl Drop for ScramBudgetFixture {
    fn drop(&mut self) {
        self.server.0.close();
        for user in ["pg17_budget", "pg17_in_range", "pg17_upper"] {
            let _ = self.admin.execute(&format!("DROP USER '{user}'@'%'"));
        }
        let _ = self.pg_admin.execute("DROP DATABASE pg17_budget");
    }
}

fn assert_budget_login(socket: &mut (impl Read + Write), signature: &str) -> Vec<u8> {
    assert!(
        scram_auth_message(socket, 12) == signature.as_bytes(),
        "server signature must match the client's derivation"
    );
    assert!(scram_auth_message(socket, 0).is_empty());
    let key = loop {
        let (tag, body) = message(socket);
        if tag == b'K' {
            break body;
        }
        assert_eq!(tag, b'S');
    };
    assert_eq!(message(socket), (b'Z', b"I".to_vec()));
    send(socket, b'Q', b"SELECT 1\0");
    let (tag, columns) = message(socket);
    assert_eq!(tag, b'T');
    let name_end = columns[2..].iter().position(|&byte| byte == 0).unwrap() + 2;
    assert_eq!(&columns[name_end + 7..name_end + 11], &23u32.to_be_bytes());
    assert_eq!(message(socket), (b'D', b"\0\x01\0\0\0\x011".to_vec()));
    assert_eq!(message(socket).0, b'C');
    assert_eq!(message(socket), (b'Z', b"I".to_vec()));
    send(socket, b'X', b"");
    assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    key
}

fn scram_shutdown_clients(fixture: &ScramBudgetFixture) -> Vec<ScramShutdownClient> {
    let mut clients = Vec::new();
    for stage in [
        "before client-first",
        "after server-first",
        "partial client-final",
    ] {
        let mut socket = fixture.connect("pg17_budget");
        let context = fixture.driver.latest_context();
        assert_eq!(context.user_identity().unwrap(), "", "{stage}");
        if stage != "before client-first" {
            let (_, response, _) = scram_client_proof(&mut socket, b"pencil", "n", "");
            if stage == "partial client-final" {
                let mut frame = Vec::new();
                send(&mut frame, b'p', response.as_bytes());
                socket.write_all(&frame[..6]).unwrap();
                socket.flush().unwrap();
            }
        }
        clients.push(ScramShutdownClient {
            stage,
            socket,
            context,
        });
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while fixture.service.resource_counts() != (0, 3, 3) {
        assert!(
            Instant::now() < deadline,
            "expected three pending PG workers"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fixture.driver.session_counts(), (3, 3, 3));
    assert_eq!(fixture.ids.allocated_count(), 3);
    clients
}

struct ScramShutdownClient {
    stage: &'static str,
    socket: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    context: Arc<dyn crate::conn::TiDBContext>,
}

fn assert_scram_context_closed(context: &dyn crate::conn::TiDBContext, stage: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while context.user_identity().is_ok() {
        assert!(Instant::now() < deadline, "{stage}: context still open");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(context.last_statement(), "", "{stage}");
}

fn assert_scram_healthy(mut socket: impl Read + Write) {
    let (_, response, signature) = scram_client_proof(&mut socket, b"pencil", "n", "");
    send(&mut socket, b'p', response.as_bytes());
    assert_budget_login(&mut socket, &signature);
}

fn assert_scram_transport_closed(socket: &mut impl Read, stage: &str) {
    let result = socket.read(&mut [0]);
    assert!(
        matches!(result, Ok(0))
            || matches!(&result, Err(error) if matches!(error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset)),
        "{stage}: expected transport closure with no further PostgreSQL message"
    );
}

fn assert_scram_workers_reaped(fixture: &ScramBudgetFixture) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let counts = fixture.service.resource_counts();
        if counts == (0, 0, 0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected idle active/socket/worker counts (0, 0, 0), got {counts:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn pg15_auth_redaction_request_debug() {
    let request = AuthRequest {
        identity: AuthIdentity {
            username: "pg19-debug-user".into(),
            hostname: "pg19-debug-host".into(),
            plugin: "pg19-debug-plugin".into(),
        },
        auth_data: b"pg19-debug-password".to_vec(),
        salt: b"pg19-debug-proof".to_vec(),
        tls_state: None,
        attributes: [("pg19-debug-option".into(), "pg19-debug-config".into())].into(),
    };
    let debug = format!("{request:?}");
    assert!(debug.contains("AuthRequest"));
    for (label, value) in [
        ("user", request.identity.username.as_bytes()),
        ("host", request.identity.hostname.as_bytes()),
        ("plugin", request.identity.plugin.as_bytes()),
        ("password", request.auth_data.as_slice()),
        ("proof", request.salt.as_slice()),
        ("config", b"pg19-debug-config"),
    ] {
        assert_auth_material_absent(debug.as_bytes(), label, value);
        let bytes = format!("{value:?}");
        assert_auth_material_absent(debug.as_bytes(), label, bytes.as_bytes());
    }
    let params = b"user\0pg19-startup-user\0pg19-startup-key\0pg19-startup-value\0\0";
    let mut packet = ((8 + params.len()) as u32).to_be_bytes().to_vec();
    packet.extend_from_slice(&crate::pg_protocol::PROTOCOL_VERSION.to_be_bytes());
    packet.extend_from_slice(params);
    let startup = crate::pg_protocol::parse_startup(&packet).unwrap();
    let debug = format!("{startup:?}");
    assert!(debug.contains("StartupMessage"));
    for label in [
        b"pg19-startup-user".as_slice(),
        b"pg19-startup-key",
        b"pg19-startup-value",
    ] {
        assert_auth_material_absent(debug.as_bytes(), "startup Debug", label);
    }
    packet.pop();
    packet.extend_from_slice(b"pg19-startup-key\0duplicate\0\0");
    let length = packet.len() as u32;
    packet[..4].copy_from_slice(&length.to_be_bytes());
    let duplicate = crate::pg_protocol::parse_startup(&packet).unwrap_err();
    assert_eq!(
        duplicate,
        crate::pg_protocol::StartupError::DuplicateParameter
    );
    let diagnostic = format!("{duplicate} {duplicate:?}");
    assert_auth_material_absent(
        diagnostic.as_bytes(),
        "startup parameter name",
        b"pg19-startup-key",
    );
}

#[test]
fn pg15_auth_redaction_io_error() {
    let marker = "pg19-bottom-layer-secret";
    let mut output = Vec::new();
    let error = io::Error::new(io::ErrorKind::InvalidData, marker);
    write_connection_failure(&mut output, &error).unwrap();
    assert_auth_material_absent(&output, "underlying I/O error", marker.as_bytes());
    assert_terminal_protocol_error(&output, b"MPostgreSQL connection failed");
}

fn assert_auth_material_absent(output: &[u8], label: &str, value: &[u8]) {
    assert!(!value.is_empty(), "missing fixture value for {label}");
    assert!(
        !output.windows(value.len()).any(|window| window == value),
        "diagnostics contain the {label} fixture"
    );
}

#[test]
fn pg15_auth_redaction_tls_scram() {
    use astersql_sessionctx_vardef::ProcessGeneralLog;
    use astersql_util_logutil::log::{background_logger, general_logger, slow_query_logger};
    const USER: &str = "pg17_budget";
    const UNKNOWN: &str = "pg19_unknown";
    const PASSWORD: &[u8] = b"pg19-private-password";
    const WRONG_PASSWORD: &[u8] = b"pg19-wrong-password";
    const CONFIG: &str = "pg19-private-config";
    const SALT: &str = "W22ZaJ0SNY7soEsUEjb6gQ==";

    struct RestoreGeneralLog(bool);
    impl Drop for RestoreGeneralLog {
        fn drop(&mut self) {
            ProcessGeneralLog.Store(self.0);
        }
    }
    let _restore_general_log = RestoreGeneralLog(ProcessGeneralLog.Load());
    ProcessGeneralLog.Store(true);
    let logs = [background_logger(), general_logger(), slow_query_logger()].map(|logger| {
        let start = logger.entries().len();
        (logger, start)
    });
    let fixture = ScramBudgetFixture::start();
    let mut salted = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        4096.try_into().unwrap(),
        &STANDARD.decode(SALT).unwrap(),
        PASSWORD,
        &mut salted,
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, &salted);
    let stored = STANDARD.encode(digest::digest(
        &digest::SHA256,
        hmac::sign(&key, b"Client Key").as_ref(),
    ));
    let server_key = STANDARD.encode(hmac::sign(&key, b"Server Key").as_ref());
    let verifier = format!("SCRAM-SHA-256$4096:{SALT}${stored}:{server_key}");
    fixture
        .admin
        .execute("DROP USER 'pg17_budget'@'%'")
        .unwrap();
    assert!(fixture.admin.execute(&format!(
        "CREATE USER '{USER}'@'%' IDENTIFIED WITH 'postgresql_scram_sha256' AS '{verifier}' REQUIRE SSL"
    )).is_ok(), "import the isolated verifier");

    let mut healthy = fixture.connect(USER);
    let (_, response, signature) = scram_client_proof(&mut healthy, PASSWORD, "n", "");
    send(&mut healthy, b'p', response.as_bytes());
    let cancel_key = assert_budget_login(&mut healthy, &signature);
    fixture.await_idle();

    let failed = |user, password: &[u8]| {
        let mut socket = fixture.connect(user);
        let context = fixture.driver.latest_context();
        let first = "n=,r=client-nonce";
        scram_initial(&mut socket, MECHANISM, "n,,n=,r=client-nonce");
        let challenge = String::from_utf8(scram_auth_message(&mut socket, 11)).unwrap();
        let (nonce, rest) = challenge.split_once(",s=").unwrap();
        let (challenge_salt, iterations) = rest.split_once(",i=").unwrap();
        assert_eq!(STANDARD.decode(challenge_salt).unwrap().len(), 16);
        assert_eq!(iterations, "4096");
        let (_, response, _) = scram_proof_for_parameters(
            password,
            "n,,",
            first,
            &challenge,
            nonce.strip_prefix("r=").unwrap(),
            challenge_salt,
        );
        send(&mut socket, b'p', response.as_bytes());
        let (tag, error) = message(&mut socket);
        assert_eq!(tag, b'E');
        assert!(
            error
                .split(|&byte| byte == 0)
                .any(|field| field == b"C28P01")
        );
        assert_scram_transport_closed(&mut socket, "rejected proof");
        assert_scram_context_closed(context.as_ref(), "rejected proof");
        (error, challenge_salt.to_owned(), response)
    };
    let (wrong_error, _, wrong_response) = failed(USER, WRONG_PASSWORD);
    let (unknown_error, unknown_salt, unknown_response) = failed(UNKNOWN, PASSWORD);
    let (repeated_error, repeated_salt, repeated_response) = failed(UNKNOWN, PASSWORD);
    assert!(unknown_error == wrong_error && repeated_error == wrong_error);
    assert!(
        unknown_salt == repeated_salt,
        "the salt must be stable across attempts"
    );

    let address = fixture.server.0.postgres_listener_addr().unwrap();
    let mut bad_tls = TcpStream::connect(address).unwrap();
    bad_tls
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    bad_tls.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f").unwrap();
    let mut answer = [0];
    bad_tls.read_exact(&mut answer).unwrap();
    assert_eq!(answer, *b"S");
    let mut bad_record = vec![23, 3, 3, 0, CONFIG.len() as u8];
    bad_record.extend_from_slice(CONFIG.as_bytes());
    bad_tls.write_all(&bad_record).unwrap();
    let mut alert = [0; 64];
    loop {
        match bad_tls.read(&mut alert) {
            Ok(0) => break,
            Ok(count) => {
                assert_auth_material_absent(&alert[..count], "TLS input", CONFIG.as_bytes())
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => break,
            Err(_) => panic!("TLS handshake failure did not close"),
        }
    }

    let mut invalid_startup = tls_connect(address, &fixture.client);
    let mut startup = 196610u32.to_be_bytes().to_vec();
    startup.extend_from_slice(format!("user\0{USER}\0{CONFIG}\0value\0\0").as_bytes());
    invalid_startup
        .write_all(&((startup.len() + 4) as u32).to_be_bytes())
        .unwrap();
    invalid_startup.write_all(&startup).unwrap();
    invalid_startup.flush().unwrap();
    let (tag, startup_error) = message(&mut invalid_startup);
    assert_eq!(tag, b'E');
    assert!(
        startup_error
            .split(|&byte| byte == 0)
            .any(|field| field == b"C0A000")
    );
    assert_scram_transport_closed(&mut invalid_startup, "invalid startup option");
    assert_auth_material_absent(&startup_error, "startup config", CONFIG.as_bytes());

    fixture.await_idle();
    assert_scram_workers_reaped(&fixture);
    let pending = || {
        let mut socket = fixture.connect(USER);
        let context = fixture.driver.latest_context();
        let (_, response, signature) = scram_client_proof(&mut socket, PASSWORD, "n", "");
        let mut partial = Vec::new();
        send(&mut partial, b'p', response.as_bytes());
        socket.write_all(&partial[..partial.len() - 1]).unwrap();
        socket.flush().unwrap();
        assert_eq!(fixture.service.resource_counts(), (0, 1, 1));
        assert_eq!(fixture.ids.allocated_count(), 1);
        (socket, context, response, signature)
    };
    let (mut expired, context, expired_response, expired_signature) = pending();
    expired
        .sock
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    assert_scram_transport_closed(&mut expired, "authentication deadline");
    assert_scram_context_closed(context.as_ref(), "authentication deadline");
    drop(context);
    fixture.await_idle();
    assert_scram_workers_reaped(&fixture);

    let (mut stopping, context, stopping_response, stopping_signature) = pending();
    fixture.server.0.close();
    assert_scram_transport_closed(&mut stopping, "authentication shutdown");
    assert_scram_context_closed(context.as_ref(), "authentication shutdown");
    drop(context);
    fixture.finish();

    let cert = fixture._certificates.0.join("cert.pem");
    let key = fixture._certificates.0.join("key.pem");
    let reopened = start_server_with_runtime(
        listener_config(&cert, &key),
        fixture.driver.clone(),
        fixture.ids.clone(),
    );
    let mut healthy = scram_budget_connect(
        reopened.0.postgres_listener_addr().unwrap(),
        &fixture.client,
        USER,
    );
    let (_, recovery_response, recovery_signature) =
        scram_client_proof(&mut healthy, PASSWORD, "n", "");
    send(&mut healthy, b'p', recovery_response.as_bytes());
    let recovery_cancel_key = assert_budget_login(&mut healthy, &recovery_signature);
    let service = reopened.0.postgres_service_for_test();
    reopened.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(fixture.ids.allocated_count(), 0);

    let private_pem = std::fs::read_to_string(key).unwrap();
    let private_key_line = private_pem.lines().nth(1).unwrap();
    let entries = logs.map(|(logger, start)| format!("{:?}", &logger.entries()[start..]));
    assert!(
        entries[1].contains("[SCRAM credential statement redacted]"),
        "the credential import must exercise the real General Log"
    );
    for diagnostics in [wrong_error.as_slice(), startup_error.as_slice()]
        .into_iter()
        .chain(entries.iter().map(|entry| entry.as_bytes()))
    {
        for (label, secret) in [
            ("password", PASSWORD),
            ("wrong password", WRONG_PASSWORD),
            ("verifier", verifier.as_bytes()),
            ("stored key", stored.as_bytes()),
            ("server key", server_key.as_bytes()),
            ("cancel key", &cancel_key[4..]),
            ("recovery cancel key", &recovery_cancel_key[4..]),
            ("private key", private_key_line.as_bytes()),
            ("startup config", CONFIG.as_bytes()),
        ] {
            assert_auth_material_absent(diagnostics, label, secret);
            let debug = format!("{secret:?}");
            assert_auth_material_absent(diagnostics, label, debug.as_bytes());
        }
        for response in [
            &response,
            &wrong_response,
            &unknown_response,
            &repeated_response,
            &expired_response,
            &stopping_response,
            &recovery_response,
        ] {
            assert_auth_material_absent(
                diagnostics,
                "proof",
                response.rsplit_once(",p=").unwrap().1.as_bytes(),
            );
        }
        for signature in [
            &signature,
            &expired_signature,
            &stopping_signature,
            &recovery_signature,
        ] {
            assert_auth_material_absent(
                diagnostics,
                "signature",
                signature.strip_prefix("v=").unwrap().as_bytes(),
            );
        }
    }
    let certificate_path = fixture._certificates.0.clone();
    drop(fixture);
    assert!(!certificate_path.exists());
}

#[test]
fn pg15_scram_shutdown_disconnect_reaps_all_stages() {
    let fixture = ScramBudgetFixture::start();
    let contexts: Vec<_> = scram_shutdown_clients(&fixture)
        .into_iter()
        .map(
            |ScramShutdownClient {
                 stage,
                 socket,
                 context,
             }| {
                drop(socket);
                (stage, context)
            },
        )
        .collect();
    for (stage, context) in &contexts {
        assert_scram_context_closed(context.as_ref(), stage);
    }
    drop(contexts);
    fixture.await_idle();
    assert_scram_workers_reaped(&fixture);
    assert_scram_healthy(fixture.connect("pg17_budget"));
    fixture.finish();
}

#[test]
fn pg15_scram_shutdown_deadline_reaps_all_stages() {
    let fixture = ScramBudgetFixture::start();
    let clients = scram_shutdown_clients(&fixture);
    for ScramShutdownClient {
        stage,
        mut socket,
        context,
    } in clients
    {
        socket
            .sock
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        assert_scram_transport_closed(&mut socket, stage);
        assert_scram_context_closed(context.as_ref(), stage);
    }
    fixture.await_idle();
    assert_scram_workers_reaped(&fixture);
    assert_scram_healthy(fixture.connect("pg17_budget"));
    fixture.finish();
}

#[test]
fn pg15_scram_shutdown_stop_reaps_all_stages() {
    let fixture = ScramBudgetFixture::start();
    let clients = scram_shutdown_clients(&fixture);
    let address = fixture.server.0.postgres_listener_addr().unwrap();
    let started = Instant::now();
    fixture.server.0.close();
    assert!(started.elapsed() < Duration::from_secs(5));
    for ScramShutdownClient {
        stage,
        mut socket,
        context,
    } in clients
    {
        assert_scram_transport_closed(&mut socket, stage);
        assert!(
            context.user_identity().is_err(),
            "{stage}: context still open"
        );
        assert_eq!(context.last_statement(), "", "{stage}");
    }
    assert!(fixture.server.0.postgres_listener_addr().is_none());
    assert!(TcpStream::connect(address).is_err());
    fixture.finish();
    fixture.service.close();
    assert_eq!(fixture.service.resource_counts(), (0, 0, 0));

    let cert = fixture._certificates.0.join("cert.pem");
    let key = fixture._certificates.0.join("key.pem");
    let restarted = start_server_with_runtime(
        listener_config(&cert, &key),
        fixture.driver.clone(),
        fixture.ids.clone(),
    );
    let restarted_service = restarted.0.postgres_service_for_test();
    assert_scram_healthy(scram_budget_connect(
        restarted.0.postgres_listener_addr().unwrap(),
        &fixture.client,
        "pg17_budget",
    ));
    restarted.0.close();
    assert_eq!(restarted_service.resource_counts(), (0, 0, 0));
    assert_eq!(fixture.driver.session_counts(), (4, 4, 0));
    assert_eq!(fixture.ids.allocated_count(), 0);
}

#[test]
fn pg15_scram_shutdown_rejects_queued_sql_and_keeps_cancel_separate() {
    let fixture = ScramBudgetFixture::start();
    let mut pending = fixture.connect("pg17_budget");
    let context = fixture.driver.latest_context();
    let (_, _, _) = scram_client_proof(&mut pending, b"pencil", "n", "");
    assert_eq!(fixture.service.resource_counts().0, 0);
    assert_eq!(fixture.ids.allocated_count(), 1);

    // Independent CancelRequest, with a synthetic key, creates no session
    // and does not authenticate or close the ongoing SCRAM connection.
    let address = fixture.server.0.postgres_listener_addr().unwrap();
    cancel_packet(address, &[0; 36]);
    assert_eq!(fixture.driver.session_counts(), (1, 1, 1));
    assert_eq!(context.user_identity().unwrap(), "");

    send(&mut pending, b'Q', b"CREATE DATABASE pg17_never_created\0");
    assert_scram_rejected(&mut pending, b"C08P01");
    assert_scram_context_closed(context.as_ref(), "queued Query");
    drop(context);
    fixture.finish();
}

#[test]
fn pg15_scram_budget_deadline_boundary() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let mut socket = crate::pg_transport::PgTransport::Plain(
        crate::pg_transport::PgDeadlineIo::new(stream, None),
    );
    let boundary = Instant::now() + Duration::from_secs(10);
    socket.begin_authentication(boundary).unwrap();
    let crate::pg_transport::PgTransport::Plain(io) = socket else {
        unreachable!()
    };
    let tick = Duration::from_nanos(1);
    assert_eq!(io.remaining(|| boundary - tick).unwrap(), Some(tick));
    for now in [boundary, boundary + tick] {
        assert_eq!(
            io.remaining(|| now).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
    }
}

#[test]
fn pg15_scram_budget_total_deadline() {
    let fixture = ScramBudgetFixture::start();
    let service = &fixture.service;
    let mut first = fixture.connect("pg17_budget");
    let first_context = fixture.driver.latest_context();
    let mut final_socket = fixture.connect("pg17_budget");
    let final_context = fixture.driver.latest_context();
    for context in [&first_context, &final_context] {
        assert_eq!(context.user_identity().unwrap(), "");
    }
    let mut initial_wire = Vec::new();
    scram_initial(&mut initial_wire, MECHANISM, "n,,n=,r=client-nonce");
    let started = Instant::now();
    for index in 0..3 {
        first.write_all(&initial_wire[index..=index]).unwrap();
        first.flush().unwrap();
        std::thread::sleep(Duration::from_secs(2));
    }
    // The second exchange spends time in both phases. Each gap is well below
    // the socket timeout and a per-round deadline would still accept its proof.
    let (_, final_body, _) = scram_client_proof(&mut final_socket, b"pencil", "n", "");
    let mut final_wire = Vec::new();
    send(&mut final_wire, b'p', final_body.as_bytes());
    for index in 0..3 {
        for (socket, byte) in [
            (&mut first, initial_wire[3 + index]),
            (&mut final_socket, final_wire[index]),
        ] {
            socket.write_all(&[byte]).unwrap();
            socket.flush().unwrap();
        }
        assert_eq!(service.resource_counts(), (0, 2, 2));
        assert_eq!(fixture.ids.allocated_count(), 2);
        std::thread::sleep(Duration::from_millis(1400));
    }
    assert!(started.elapsed() >= Duration::from_secs(10));
    for (socket, rest) in [
        (&mut first, &initial_wire[6..]),
        (&mut final_socket, &final_wire[3..]),
    ] {
        // A late write can still be accepted in the local TCP send buffer.
        let _ = socket.write_all(rest).and_then(|()| socket.flush());
        let result = socket.read(&mut [0]);
        assert!(
            matches!(result, Ok(0))
                || matches!(&result, Err(error) if matches!(error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset)),
            "expired authentication sent another PG message or stayed open"
        );
    }
    for context in [first_context, final_context] {
        assert!(
            context.user_identity().is_err(),
            "authentication context closed"
        );
        assert_eq!(context.last_statement(), "");
    }
    fixture.await_idle();
    let mut healthy = fixture.connect("pg17_budget");
    let (_, response, signature) = scram_client_proof(&mut healthy, b"pencil", "n", "");
    send(&mut healthy, b'p', response.as_bytes());
    assert_budget_login(&mut healthy, &signature);
    fixture.finish();
}

#[test]
fn pg15_scram_budget_exchange_bytes_and_rounds() {
    const WIRE_LIMIT: usize = 8192;
    let fixture = ScramBudgetFixture::start();
    for (user, iterations) in [("pg17_in_range", 4097), ("pg17_upper", 1_000_000)] {
        let mut socket = fixture.connect(user);
        scram_initial(&mut socket, MECHANISM, "n,,n=,r=client-nonce,i=2147483647");
        assert!(
            scram_auth_message(&mut socket, 11).ends_with(format!(",i={iterations}").as_bytes())
        );
        drop(socket);
        fixture.await_idle();
    }

    for wire_bytes in [WIRE_LIMIT - 1, WIRE_LIMIT, WIRE_LIMIT + 1] {
        let mut socket = fixture.connect("pg17_budget");
        let context = fixture.driver.latest_context();
        assert_eq!(context.user_identity().unwrap(), "");
        let mut initial_wire = Vec::new();
        const FIRST_BARE: &str = "n=,r=client-nonce,x=";
        scram_initial(&mut initial_wire, MECHANISM, &format!("n,,{FIRST_BARE}"));
        // The fixture sends a 12-byte nonce, and the server adds 24 printable
        // bytes. c=biws,r= and ,p= add 12 bytes, the encoded proof 44.
        const FINAL_WIRE_LEN: usize = 5 + 12 + 24 + 12 + 44;
        let padding = "a".repeat(wire_bytes - initial_wire.len() - FINAL_WIRE_LEN);
        let first_bare = format!("{FIRST_BARE}{padding}");
        initial_wire.clear();
        scram_initial(&mut initial_wire, MECHANISM, &format!("n,,{first_bare}"));
        socket.write_all(&initial_wire).unwrap();
        socket.flush().unwrap();
        let challenge = String::from_utf8(scram_auth_message(&mut socket, 11)).unwrap();
        let (_, response, signature) =
            scram_proof_for_challenge(b"pencil", "n,,", &first_bare, &challenge);
        assert_eq!(initial_wire.len() + response.len() + 5, wire_bytes);
        if wire_bytes <= WIRE_LIMIT {
            send(&mut socket, b'p', response.as_bytes());
            assert_budget_login(&mut socket, &signature);
        } else {
            // Reject from the length header without waiting on or allocating the body.
            let mut header = vec![b'p'];
            header.extend_from_slice(&((response.len() + 4) as u32).to_be_bytes());
            socket.write_all(&header).unwrap();
            socket.flush().unwrap();
            socket
                .sock
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert_scram_rejected(&mut socket, b"C08P01");
            assert!(
                context.user_identity().is_err(),
                "authentication context closed"
            );
            assert_eq!(context.last_statement(), "");
        }
        drop(context);
        fixture.await_idle();
    }

    // A repeated initial response in the second slot cannot restart the
    // exchange or let a third response or a queued SQL command execute.
    let mut socket = fixture.connect("pg17_budget");
    let context = fixture.driver.latest_context();
    assert_eq!(context.user_identity().unwrap(), "");
    let (_, response, _) = scram_client_proof(&mut socket, b"pencil", "n", "");
    let mut pipelined = Vec::new();
    scram_initial(&mut pipelined, MECHANISM, "n,,n=,r=client-nonce");
    send(&mut pipelined, b'p', response.as_bytes());
    send(
        &mut pipelined,
        b'Q',
        b"CREATE DATABASE pg17_never_created\0",
    );
    socket.write_all(&pipelined).unwrap();
    socket.flush().unwrap();
    assert_scram_rejected(&mut socket, b"C08P01");
    assert!(
        context.user_identity().is_err(),
        "authentication context closed"
    );
    assert_eq!(context.last_statement(), "");
    drop(context);
    fixture.finish();
}

#[test]
fn pg15_scram_replay_isolates_pending_exchanges() {
    const FIRST_BARE: &str = "n=,r=client-nonce";
    let first = format!("n,,{FIRST_BARE}");
    let initial = [
        MECHANISM.as_bytes(),
        b"\0",
        &i32::try_from(first.len()).unwrap().to_be_bytes(),
        first.as_bytes(),
    ]
    .concat();

    let challenge = |user: &str, peer_host: &str, suffix: &[u8]| {
        ClientFirst::parse_initial(&initial)
            .expect("synthetic client-first must parse")
            .challenge(
                PgScramCredentials {
                    login_user: user.into(),
                    matched_user: user.into(),
                    peer_host: peer_host.into(),
                    matched_host: "%".into(),
                    verifier: PgScramVerifier::parse(Some(RFC_SCRAM_VERIFIER))
                        .expect("public verifier fixture must parse"),
                },
                suffix,
            )
    };

    for second_user in ["fixture_reader", "fixture_operator"] {
        // Identical client-first and verifier isolate the server challenge and
        // authenticated identity as the state specific to each exchange.
        let first = challenge("fixture_reader", "peer-a", &[0x01; 18]);
        let second = challenge(second_user, "peer-b", &[0x02; 18]);
        assert!(
            first.server_first() != second.server_first(),
            "distinct server suffixes must produce distinct challenges"
        );

        let bad_nonce = challenge("fixture_reader", "peer-c", &[0x03; 18]);
        let invalid_response = format!(
            "c=biws,r=client-nonce-unissued,p={}",
            STANDARD.encode([0_u8; 32])
        );
        assert!(
            matches!(
                bad_nonce.verify_final(invalid_response.as_bytes()),
                Err(FinalError::Invalid)
            ),
            "an unissued nonce must fail validation before identity handoff"
        );

        let bad_proof = challenge("fixture_reader", "peer-d", &[0x04; 18]);
        let (_, invalid_response, _) = scram_proof_for_challenge(
            b"pencil",
            "n,,",
            "n=,r=client-nonce,z=unissued",
            bad_proof.server_first(),
        );
        assert!(
            matches!(
                bad_proof.verify_final(invalid_response.as_bytes()),
                Err(FinalError::InvalidPassword)
            ),
            "the issued nonce alone cannot authenticate a different transcript"
        );

        for (pending, user, peer) in [
            (second, second_user, "peer-b"),
            (first, "fixture_reader", "peer-a"),
        ] {
            let (_, response, expected_signature) =
                scram_proof_for_challenge(b"pencil", "n,,", FIRST_BARE, pending.server_first());
            let Ok((signature, identity)) = pending.verify_final(response.as_bytes()) else {
                panic!("each pending exchange must still accept its own proof");
            };
            assert!(
                signature == expected_signature,
                "each server signature must match its own transcript"
            );
            assert_eq!(
                identity.into_parts(),
                (user.into(), peer.into(), "%".into())
            );
        }
    }
}

#[test]
fn pg15_scram_identity() {
    let (domain, admin) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let mut pg_admin = astersql_session::runtime::ConcreteSession::new_with_dialect(
        domain.clone(),
        astersql_parser_ast::SqlDialect::PostgreSQL,
    );
    pg_admin.SetAuthenticatedUser("root".into(), true);
    pg_admin
        .execute("CREATE DATABASE pg13_identity_db")
        .unwrap();
    for user in ["pg13_reader", "pg13_operator"] {
        import_scram_user(&admin, user);
    }
    admin
        .execute("GRANT CONNECTION_ADMIN ON *.* TO 'pg13_operator'@'%'")
        .unwrap();
    admin
        .execute("GRANT PROCESS ON *.* TO 'pg13_operator'@'%'")
        .unwrap();

    let certificates = CertificateDirectory::self_signed();
    let certificate = certificates.0.join("cert.pem");
    let client = client_config(&certificate);
    let config = listener_config(&certificate, &certificates.0.join("key.pem"));
    let driver = Arc::new(ObservedDriver::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::SecureUnsupported,
    )));
    let ids = Arc::new(ObservedConnectionDomain::new(Arc::new(
        CanonicalConnectionDomain::new(domain),
    )));
    let server = start_server_with_runtime(config, driver.clone(), ids.clone());
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);

    let login = |user: &str, client_first_user: &str, active_before| {
        let mut socket = tls_connect(addr, &client);
        let mut packet = 196610u32.to_be_bytes().to_vec();
        packet
            .extend_from_slice(format!("user\0{user}\0database\0pg13_identity_db\0\0").as_bytes());
        socket
            .write_all(&((packet.len() + 4) as u32).to_be_bytes())
            .unwrap();
        socket.write_all(&packet).unwrap();
        socket.flush().unwrap();
        assert_eq!(scram_auth_message(&mut socket, 10), b"SCRAM-SHA-256\0\0");
        let context = driver.latest_context();
        let (nonce, final_message, signature) =
            scram_client_proof(&mut socket, b"pencil", "n", client_first_user);
        assert_eq!(service.resource_counts().0, active_before);
        assert_eq!(context.user_identity().unwrap(), "");
        assert_eq!(context.last_statement(), "");

        send(&mut socket, b'p', final_message.as_bytes());
        assert!(
            scram_auth_message(&mut socket, 12) == signature.as_bytes(),
            "server signature must match the client's derivation"
        );
        assert!(scram_auth_message(&mut socket, 0).is_empty());
        loop {
            let (tag, body) = message(&mut socket);
            if tag == b'K' {
                assert_eq!(body.len(), 36);
                break;
            }
            assert_eq!(tag, b'S');
        }
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        (socket, context, nonce)
    };

    fn assert_current_user(socket: &mut (impl Read + Write), expected: &str) {
        send(socket, b'Q', b"SELECT current_user\0");
        let (tag, description) = message(socket);
        if tag == b'E' {
            let state = description
                .split(|&byte| byte == 0)
                .find(|field| field.len() == 6 && field[0] == b'C')
                .and_then(|field| std::str::from_utf8(&field[1..]).ok());
            panic!("current_user failed with SQLSTATE {state:?}");
        }
        assert_eq!(tag, b'T');
        assert_eq!(&description[..2], &1u16.to_be_bytes());
        let name_end = description[2..].iter().position(|&b| b == 0).unwrap() + 2;
        assert_eq!(&description[2..name_end], b"current_user");
        assert_eq!(
            &description[name_end + 7..name_end + 11],
            &19u32.to_be_bytes()
        );
        let mut row = 1u16.to_be_bytes().to_vec();
        row.extend_from_slice(&(expected.len() as u32).to_be_bytes());
        row.extend_from_slice(expected.as_bytes());
        assert_eq!(message(socket), (b'D', row));
        assert_eq!(message(socket), (b'C', b"SELECT 1\0".to_vec()));
        assert_eq!(message(socket), (b'Z', b"I".to_vec()));
    }

    let (mut reader, reader_context, reader_nonce) = login("pg13_reader", "root", 0);
    let (mut operator, operator_context, operator_nonce) = login("pg13_operator", "", 1);
    assert!(
        reader_nonce != operator_nonce,
        "independent TLS logins with the same client nonce must receive distinct server nonces"
    );
    assert_eq!(service.resource_counts().0, 2);
    assert_eq!(ids.allocated_count(), 2);
    for (socket, context, expected) in [
        (&mut reader, &reader_context, "pg13_reader"),
        (&mut operator, &operator_context, "pg13_operator"),
    ] {
        assert_eq!(context.user_identity().unwrap(), format!("{expected}@%"));
        assert_eq!(
            context.pg_session_identity().unwrap(),
            (expected.into(), expected.into())
        );
        assert_current_user(socket, expected);
    }
    assert!(operator_context.is_connection_admin());
    assert!(
        !reader_context.is_connection_admin(),
        "an ungranted session must have no connection-admin privilege"
    );

    send(&mut operator, b'X', b"");
    assert_eq!(operator.read(&mut [0]).unwrap(), 0);
    drop(operator_context);
    assert_current_user(&mut reader, "pg13_reader");
    assert!(!reader_context.is_connection_admin());
    send(&mut reader, b'X', b"");
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    drop(reader_context);
    server.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);
    assert_eq!(driver.session_counts(), (2, 2, 0));
    admin
        .execute("DROP USER 'pg13_reader'@'%', 'pg13_operator'@'%'")
        .unwrap();
    pg_admin.execute("DROP DATABASE pg13_identity_db").unwrap();
    let certificate_path = certificates.0.clone();
    drop(certificates);
    assert!(!certificate_path.exists());
}

#[test]
fn pg15_scram_authorization() {
    use astersql_parser_ast::SqlDialect;
    use astersql_session::runtime::{
        ConcreteSession, CreateAnalyzeSession, PgDatabaseCommand, PgSchemaCommand,
    };

    const QUERY: &[u8] = b"SELECT id FROM public.auth_probe\0";
    let (domain, native_admin) = CreateAnalyzeSession().unwrap();
    import_scram_user(&native_admin, "scram_reader");
    let mut database_admin =
        ConcreteSession::new_with_dialect(domain.clone(), SqlDialect::PostgreSQL);
    database_admin.SetAuthenticatedUser("root".into(), true);
    database_admin
        .execute("CREATE DATABASE scram_authz")
        .unwrap();
    let mut owner = ConcreteSession::new_with_dialect(domain.clone(), SqlDialect::PostgreSQL);
    owner.SetAuthenticatedUser("root".into(), true);
    owner.execute("USE scram_authz").unwrap();
    owner
        .pg_schema_command(&PgSchemaCommand::Owner {
            schema: "public".into(),
            owner: "root".into(),
        })
        .unwrap();
    // The direct session takes physical names. The listener resolves public.auth_probe.
    owner
        .execute("CREATE TABLE auth_probe (id integer)")
        .unwrap();
    owner.execute("INSERT INTO auth_probe VALUES (1)").unwrap();
    let connect_grant = |role: &str, public, grant| {
        owner
            .pg_database_facts(Some(&PgDatabaseCommand::Privileges {
                database: "scram_authz".into(),
                role: role.into(),
                public,
                privileges: "CONNECT".into(),
                grant,
                grant_option: false,
                cascade: false,
            }))
            .unwrap();
    };
    let usage_grant = |role: &str, public, grant| {
        owner
            .pg_schema_privilege_command(&PgSchemaCommand::Privileges {
                schema: "public".into(),
                grantee: role.into(),
                public,
                privileges: "USAGE".into(),
                grant,
                grant_option: false,
                cascade: false,
            })
            .unwrap();
    };
    let select_grant = |grant| {
        owner
            .pg_schema_privilege_command(&PgSchemaCommand::TablePrivileges {
                sequence: false,
                columns: Vec::new(),
                schema: Some("public".into()),
                table: "auth_probe".into(),
                grantee: "scram_reader".into(),
                public: false,
                privileges: "SELECT".into(),
                grant,
                grant_option: false,
                cascade: false,
            })
            .unwrap();
    };
    connect_grant("PUBLIC", true, false);
    usage_grant("PUBLIC", true, false);
    connect_grant("scram_reader", false, true);
    usage_grant("scram_reader", false, true);
    select_grant(true);

    let certificates = CertificateDirectory::self_signed();
    let certificate = certificates.0.join("cert.pem");
    let client = client_config(&certificate);
    let config = listener_config(&certificate, &certificates.0.join("key.pem"));
    let driver = Arc::new(ObservedDriver::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::SecureUnsupported,
    )));
    let ids = Arc::new(ObservedConnectionDomain::new(Arc::new(
        CanonicalConnectionDomain::new(domain.clone()),
    )));
    let server = start_server_with_runtime(config, driver.clone(), ids.clone());
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);

    let await_idle = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.resource_counts().1 != 0
            || ids.allocated_count() != 0
            || driver.session_counts().2 != 0
        {
            assert!(Instant::now() < deadline, "connection cleanup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(service.resource_counts().0, 0);
    };
    let start = || {
        let mut socket = tls_connect(addr, &client);
        let packet = [
            &196610u32.to_be_bytes()[..],
            b"user\0scram_reader\0database\0scram_authz\0\0",
        ]
        .concat();
        socket
            .write_all(&((packet.len() + 4) as u32).to_be_bytes())
            .unwrap();
        socket.write_all(&packet).unwrap();
        socket.flush().unwrap();
        assert_eq!(scram_auth_message(&mut socket, 10), b"SCRAM-SHA-256\0\0");
        let context = driver.latest_context();
        let (_, response, signature) = scram_client_proof(&mut socket, b"pencil", "n", "root");
        assert_eq!(service.resource_counts().0, 0);
        assert_eq!(context.last_statement(), "");
        send(&mut socket, b'p', response.as_bytes());
        (socket, context, signature)
    };
    let login = || {
        let (mut socket, context, signature) = start();
        assert!(
            scram_auth_message(&mut socket, 12) == signature.as_bytes(),
            "server signature mismatch"
        );
        assert!(scram_auth_message(&mut socket, 0).is_empty());
        loop {
            let (tag, body) = message(&mut socket);
            if tag == b'K' {
                assert_eq!(body.len(), 36);
                break;
            }
            assert_eq!(tag, b'S');
        }
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        assert_eq!(context.user_identity().unwrap(), "scram_reader@%");
        assert_eq!(service.resource_counts().0, 1);
        socket
    };
    let finish = |mut socket: rustls::StreamOwned<rustls::ClientConnection, TcpStream>| {
        send(&mut socket, b'X', b"");
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        await_idle();
    };
    fn assert_one(socket: &mut (impl Read + Write), query: &[u8]) {
        send(socket, b'Q', query);
        let (tag, description) = message(socket);
        assert_eq!(
            tag, b'T',
            "expected row description for {query:?}, received {description:?}"
        );
        assert_eq!(&description[..2], &1u16.to_be_bytes());
        let metadata = &description[3 + description[2..].iter().position(|&b| b == 0).unwrap()..];
        assert_eq!(&metadata[6..10], &23u32.to_be_bytes());
        assert_eq!(&metadata[10..12], &4i16.to_be_bytes());
        assert_eq!(&metadata[12..16], &(-1i32).to_be_bytes());
        assert_eq!(&metadata[16..], &0i16.to_be_bytes());
        assert_eq!(message(socket), (b'D', b"\0\x01\0\0\0\x011".to_vec()));
        assert_eq!(message(socket), (b'C', b"SELECT 1\0".to_vec()));
        assert_eq!(message(socket), (b'Z', b"I".to_vec()));
    }
    fn assert_denied(socket: &mut impl Read, severity: &[u8], diagnostic: &[u8]) {
        let (tag, error) = message(socket);
        assert_eq!(tag, b'E');
        let fields: Vec<_> = error.split(|&byte| byte == 0).collect();
        let state = fields.iter().find_map(|field| field.strip_prefix(b"C"));
        assert_eq!(state, Some(b"42501".as_slice()));
        assert!(fields.contains(&severity));
        assert!(fields.iter().any(|field| field.starts_with(diagnostic)));
    }
    let check_granted = || {
        let mut socket = login();
        assert_one(&mut socket, QUERY);
        finish(socket);
    };

    check_granted();
    connect_grant("scram_reader", false, false);
    let (mut denied, context, _) = start();
    assert_denied(&mut denied, b"SFATAL", b"Mpermission denied for database");
    assert_eq!(denied.read(&mut [0]).unwrap(), 0);
    assert_eq!(context.last_statement(), "USE `scram_authz`");
    drop(context);
    drop(denied);
    await_idle();
    connect_grant("scram_reader", false, true);
    check_granted();

    let reader_usage = |grant| usage_grant("scram_reader", false, grant);
    for (set_grant, diagnostic) in [
        (
            &reader_usage as &dyn Fn(bool),
            b"Mpermission denied for schema".as_slice(),
        ),
        (&select_grant, b"Mpermission denied for table".as_slice()),
    ] {
        set_grant(false);
        let mut socket = login();
        send(&mut socket, b'Q', QUERY);
        assert_denied(&mut socket, b"SERROR", diagnostic);
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        assert_one(&mut socket, b"SELECT 1\0");
        finish(socket);
        set_grant(true);
        check_granted();
    }

    server.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);
    assert_eq!(driver.session_counts(), (7, 7, 0));
    select_grant(false);
    usage_grant("scram_reader", false, false);
    connect_grant("scram_reader", false, false);
    owner.execute("DROP TABLE auth_probe").unwrap();
    drop(owner);
    database_admin.execute("DROP DATABASE scram_authz").unwrap();
    native_admin
        .execute("DROP USER 'scram_reader'@'%'")
        .unwrap();
    let certificate_path = certificates.0.clone();
    drop(certificates);
    assert!(!certificate_path.exists());
}

// Public RFC 7677 verifier shared by the synthetic and real-account fixtures.
const RFC_SCRAM_VERIFIER: &str = concat!(
    "SCRAM-SHA-256$4096:W22ZaJ0SNY7soEsUEjb6gQ==$",
    "WG5d8oPm3OtcPnkdi4Uo7BkeZkBFzpcXkuLmtbsT4qY=:",
    "wfPLwcE6nTWhTAmQ7tl2KeoiWGPlZqQxSrmfPwDl2dU=",
);

pub(super) fn import_scram_user(admin: &astersql_session::runtime::ConcreteSession, user: &str) {
    assert!(
        admin.execute(&format!(
            "CREATE USER '{user}'@'%' IDENTIFIED WITH 'postgresql_scram_sha256' AS '{RFC_SCRAM_VERIFIER}' REQUIRE SSL"
        )).is_ok(),
        "import the shared SCRAM account"
    );
}

fn scram_auth_message(socket: &mut impl Read, code: u32) -> Vec<u8> {
    let (tag, body) = message(socket);
    let state = (tag == b'E')
        .then(|| {
            body.split(|&byte| byte == 0)
                .find(|field| field.len() == 6 && field[0] == b'C')
                .and_then(|field| std::str::from_utf8(&field[1..]).ok())
        })
        .flatten();
    let detail = [
        "could not establish PostgreSQL session identity",
        "complete PostgreSQL role facts are unavailable",
        "database role superuser policy is unknown",
        "no current database selected",
        "PostgreSQL database is unavailable",
    ]
    .into_iter()
    .find(|text| body.windows(text.len()).any(|part| part == text.as_bytes()));
    assert_eq!(
        tag, b'R',
        "expected authentication message {code}, SQLSTATE {state:?}, {detail:?}"
    );
    assert_eq!(u32::from_be_bytes(body[..4].try_into().unwrap()), code);
    body[4..].to_vec()
}

fn scram_initial(socket: &mut impl Write, mechanism: &str, first: &str) {
    let mut initial = mechanism.as_bytes().to_vec();
    initial.push(0);
    initial.extend_from_slice(&(first.len() as u32).to_be_bytes());
    initial.extend_from_slice(first.as_bytes());
    send(socket, b'p', &initial);
}

fn scram_client_proof(
    socket: &mut (impl Read + Write),
    password: &[u8],
    binding: &str,
    client_first_user: &str,
) -> (String, String, String) {
    let first_bare = format!("n={client_first_user},r=client-nonce");
    let gs2 = format!("{binding},,");
    scram_initial(socket, "SCRAM-SHA-256", &format!("{gs2}{first_bare}"));
    let server_first = String::from_utf8(scram_auth_message(socket, 11)).unwrap();
    scram_proof_for_challenge(password, &gs2, &first_bare, &server_first)
}

fn scram_proof_for_challenge(
    password: &[u8],
    gs2: &str,
    first_bare: &str,
    server_first: &str,
) -> (String, String, String) {
    let fields: Vec<_> = server_first.split(',').collect();
    assert_eq!(fields.len(), 3);
    let nonce = fields[0].strip_prefix("r=").unwrap();
    assert!(nonce.starts_with("client-nonce") && nonce.len() > "client-nonce".len());
    let salt = fields[1].strip_prefix("s=").unwrap();
    assert!(salt == "W22ZaJ0SNY7soEsUEjb6gQ==", "use the imported salt");
    assert_eq!(fields[2], "i=4096");
    scram_proof_for_parameters(password, gs2, first_bare, server_first, nonce, salt)
}

fn scram_proof_for_parameters(
    password: &[u8],
    gs2: &str,
    first_bare: &str,
    server_first: &str,
    nonce: &str,
    salt: &str,
) -> (String, String, String) {
    let final_bare = format!("c={},r={nonce}", STANDARD.encode(gs2));
    let transcript = format!("{first_bare},{server_first},{final_bare}");

    let mut salted_password = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        4096.try_into().unwrap(),
        &STANDARD.decode(salt).unwrap(),
        password,
        &mut salted_password,
    );
    let sign = |key: &[u8], data: &[u8]| hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data);
    let client_key = sign(&salted_password, b"Client Key");
    let stored_key = digest::digest(&digest::SHA256, client_key.as_ref());
    let client_signature = sign(stored_key.as_ref(), transcript.as_bytes());
    let proof: Vec<_> = client_key
        .as_ref()
        .iter()
        .zip(client_signature.as_ref())
        .map(|(key, signature)| key ^ signature)
        .collect();
    let server_key = sign(&salted_password, b"Server Key");
    let signature = sign(server_key.as_ref(), transcript.as_bytes());
    (
        nonce.to_owned(),
        format!("{final_bare},p={}", STANDARD.encode(proof)),
        format!("v={}", STANDARD.encode(signature.as_ref())),
    )
}

fn assert_scram_rejected(socket: &mut impl Read, sqlstate: &[u8]) {
    let (tag, error) = message(socket);
    assert_eq!(tag, b'E');
    assert!(
        error
            .split(|byte| *byte == 0)
            .any(|field| field == sqlstate)
    );
    assert_eq!(
        socket.read(&mut [0]).unwrap(),
        0,
        "a rejected exchange must close without Final, Ok, K, or Z"
    );
}

pub(super) fn assert_unavailable_scram_account(socket: &mut (impl Read + Write)) {
    assert_eq!(scram_auth_message(socket, 10), b"SCRAM-SHA-256\0\0");
    scram_initial(socket, MECHANISM, "n,,n=,r=client-nonce");
    let challenge = String::from_utf8(scram_auth_message(socket, 11)).unwrap();
    let (nonce, _) = challenge
        .strip_prefix("r=")
        .unwrap()
        .split_once(",s=")
        .unwrap();
    let response = format!("c=biws,r={nonce},p={}", STANDARD.encode([0; 32]));
    send(socket, b'p', response.as_bytes());
    assert_scram_rejected(socket, b"C28P01");
}

#[test]
fn startup_protocol_30_roundtrip() {
    let (domain, native) =
        astersql_session::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    native.execute("CREATE DATABASE test").unwrap();
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let service = PgService::start(
        listener,
        driver,
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut s = startup(addr, "root", 196608);
    assert_eq!(message(&mut s), (b'R', 0u32.to_be_bytes().to_vec()));
    let key = loop {
        let (tag, body) = message(&mut s);
        if tag == b'K' {
            break body;
        }
        assert_eq!(tag, b'S');
    };
    assert_eq!(key.len(), 8);
    assert_eq!(message(&mut s), (b'Z', b"I".to_vec()));
    let mut bad = startup(addr, "intruder", 196608);
    assert_unavailable_scram_account(&mut bad);
    send(&mut s, b'X', b"");
    let mut eof = [0];
    assert_eq!(s.read(&mut eof).unwrap(), 0);
    service.close();
}

#[test]
fn startup_server_version_parameter() {
    let (domain, native) =
        astersql_session::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    native.execute("CREATE DATABASE test").unwrap();
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let service = PgService::start(
        listener,
        driver,
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    for version in [196608, 196610] {
        let mut socket = startup(addr, "root", version);
        assert_eq!(message(&mut socket), (b'R', 0u32.to_be_bytes().to_vec()));
        for body in [
            b"client_encoding\0UTF8\0".as_slice(),
            b"server_encoding\0UTF8\0",
            b"standard_conforming_strings\0on\0",
            b"DateStyle\0ISO, MDY\0",
            b"TimeZone\0UTC\0",
            b"server_version\018.0 (AsterSQL)\0",
        ] {
            assert_eq!(message(&mut socket), (b'S', body.to_vec()));
        }
        let (tag, key) = message(&mut socket);
        assert_eq!(tag, b'K');
        assert_eq!(key.len(), if version == 196608 { 8 } else { 36 });
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        send(&mut socket, b'X', b"");
        let mut bad = startup(addr, "intruder", version);
        assert_unavailable_scram_account(&mut bad);
    }
    service.close();
}

#[test]
fn startup_datagrip_date_style() {
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let service = PgService::start(
        listener,
        Arc::new(ConcreteSessionDriver::new_for_test(
            domain.clone(),
            BootstrapAuthMode::InsecureRootOnly,
        )),
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    for version in [196608u32, 196610] {
        for (style, zone, digits, error_code) in [
            ("ISO", "Asia/Shanghai", "3", None),
            ("iso", "Asia/Shanghai", "2", None),
            ("ISO, MDY", "Asia/Shanghai", "1", None),
            ("SQL, DMY", "Asia/Shanghai", "3", Some("0A000")),
            ("ISO", "NoSuch/Zone", "3", Some("22023")),
            ("ISO", "UTC'; SET sql_mode='", "3", Some("0A000")),
            ("ISO", "Asia/Shanghai", "-1", Some("0A000")),
        ] {
            let mut socket = TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut body = version.to_be_bytes().to_vec();
            body.extend_from_slice(
                format!("user\0root\0client_encoding\0UTF8\0DateStyle\0{style}\0TimeZone\0{zone}\0extra_float_digits\0{digits}\0\0").as_bytes(),
            );
            socket
                .write_all(&((body.len() + 4) as u32).to_be_bytes())
                .unwrap();
            socket.write_all(&body).unwrap();
            if let Some(code) = error_code {
                let (tag, error) = message(&mut socket);
                assert_eq!(tag, b'E');
                assert!(error.windows(5).any(|w| w == code.as_bytes()));
                continue;
            }
            assert_eq!(message(&mut socket), (b'R', 0u32.to_be_bytes().to_vec()));
            let mut date_style = None;
            let mut time_zone = None;
            loop {
                let (tag, body) = message(&mut socket);
                if tag == b'S' && body.starts_with(b"DateStyle\0") {
                    date_style = Some(body.clone());
                }
                if tag == b'S' && body.starts_with(b"TimeZone\0") {
                    time_zone = Some(body.clone());
                }
                if tag == b'Z' {
                    break;
                }
                assert!(matches!(tag, b'S' | b'K'));
            }
            assert_eq!(date_style, Some(b"DateStyle\0ISO, MDY\0".to_vec()));
            assert_eq!(time_zone, Some(b"TimeZone\0Asia/Shanghai\0".to_vec()));
            send(&mut socket, b'Q', b"SELECT 1\0");
            assert_eq!(message(&mut socket).0, b'T');
            assert_eq!(message(&mut socket).0, b'D');
            assert_eq!(message(&mut socket).0, b'C');
            assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
            send(&mut socket, b'X', b"");
        }
    }
    service.close();
}

fn authenticated(addr: std::net::SocketAddr) -> (TcpStream, Vec<u8>) {
    authenticated_version(addr, 196610)
}
fn authenticated_version(addr: std::net::SocketAddr, version: u32) -> (TcpStream, Vec<u8>) {
    let mut socket = startup(addr, "root", version);
    assert_eq!(message(&mut socket).0, b'R');
    let key = loop {
        let (tag, body) = message(&mut socket);
        if tag == b'K' {
            break body;
        }
    };
    assert_eq!(key.len(), if version == 196608 { 8 } else { 36 });
    assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
    (socket, key)
}
fn cancel_packet(addr: std::net::SocketAddr, key: &[u8]) {
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    socket
        .write_all(&((key.len() + 8) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&80877102u32.to_be_bytes()).unwrap();
    socket.write_all(key).unwrap();
    if key.len() < 8 || key.len() > 260 {
        let error = message(&mut socket);
        assert_eq!(error.0, b'E');
        assert!(error.1.windows(5).any(|w| w == b"08P01"));
    }
    let mut eof = [0];
    assert_eq!(socket.read(&mut eof).unwrap(), 0);
}
#[test]
fn startup_cancel_is_scoped_and_consumed() {
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    for version in [196608, 196610] {
        cancel_is_scoped_and_consumed(version, domain.clone());
    }
}
fn cancel_is_scoped_and_consumed(version: u32, domain: Arc<astersql_domain::Domain>) {
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let service = PgService::start(
        listener,
        driver,
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let (mut a, key) = authenticated_version(addr, version);
    let (mut b, other) = authenticated_version(addr, version);
    let (mut opposite, opposite_key) =
        authenticated_version(addr, if version == 196608 { 196610 } else { 196608 });
    let pid = u32::from_be_bytes(key[..4].try_into().unwrap());
    let other_pid = u32::from_be_bytes(other[..4].try_into().unwrap());
    for should_cancel in [false, true] {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let owner = service.clone();
        let worker = std::thread::spawn(move || {
            owner
                .with_query(pid, |context| {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                    context.execute_query("select 1", false, &crate::conn::CancellationToken::new())
                })
                .unwrap()
        });
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        if should_cancel {
            cancel_packet(addr, &key);
        } else {
            let mut wrong = key.clone();
            wrong[4] ^= 1;
            cancel_packet(addr, &wrong);
            let mut cross = key[..4].to_vec();
            cross.extend_from_slice(&other[4..]);
            cancel_packet(addr, &cross);
            // Keep malformed lengths inside the initial frame's bounds so the
            // registry, rather than transport framing, rejects the secret.
            let mut oversized = key.clone();
            oversized.push(0);
            cancel_packet(addr, &oversized);
            cancel_packet(addr, &key[..key.len() - 1]);
            let mut different_version = key[..4].to_vec();
            different_version.extend_from_slice(&opposite_key[4..]);
            cancel_packet(addr, &different_version);
            let mut beyond_protocol_maximum = key[..4].to_vec();
            beyond_protocol_maximum.resize(261, 0);
            cancel_packet(addr, &beyond_protocol_maximum);
        }
        assert!(
            service
                .with_query(other_pid, |c| c.execute_query(
                    "select 2",
                    false,
                    &crate::conn::CancellationToken::new()
                ))
                .unwrap()
                .is_ok()
        );
        resume_tx.send(()).unwrap();
        let result = worker.join().unwrap();
        if should_cancel {
            assert!(result.unwrap_err().to_string().contains("interrupted"));
        } else {
            assert!(result.is_ok(), "incorrect key must not cancel target");
        }
    }
    assert!(
        service
            .with_query(pid, |c| c.execute_query(
                "select 3",
                false,
                &crate::conn::CancellationToken::new()
            ))
            .unwrap()
            .is_ok()
    );
    cancel_packet(addr, &key); // idle cancellation must not poison next query
    assert!(
        service
            .with_query(pid, |c| c.execute_query(
                "select 4",
                false,
                &crate::conn::CancellationToken::new()
            ))
            .unwrap()
            .is_ok()
    );
    send(&mut a, b'X', b"");
    let mut eof = [0];
    assert_eq!(a.read(&mut eof).unwrap(), 0);
    cancel_packet(addr, &key); // stale key is harmless
    assert!(
        service
            .with_query(other_pid, |c| c.execute_query(
                "select 5",
                false,
                &crate::conn::CancellationToken::new()
            ))
            .unwrap()
            .is_ok()
    );
    send(&mut b, b'X', b"");
    send(&mut opposite, b'X', b"");
    service.close();
}

#[test]
fn startup_negotiation_and_secure_mode_reject() {
    let (domain, _) =
        astersql_session::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    for secure in [false, true] {
        let driver = Arc::new(ConcreteSessionDriver::new_for_test(
            domain.clone(),
            BootstrapAuthMode::SecureUnsupported,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let service = PgService::start(
            listener,
            driver,
            Arc::new(CanonicalConnectionDomain::new(domain.clone())),
            secure,
        )
        .unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        for code in [80877103u32, 80877104] {
            s.write_all(&8u32.to_be_bytes()).unwrap();
            s.write_all(&code.to_be_bytes()).unwrap();
            let mut byte = [0];
            s.read_exact(&mut byte).unwrap();
            assert_eq!(&byte, b"N");
        }
        let body = b"user\0root\0\0";
        s.write_all(&((body.len() + 8) as u32).to_be_bytes())
            .unwrap();
        s.write_all(&196610u32.to_be_bytes()).unwrap();
        s.write_all(body).unwrap();
        assert_eq!(message(&mut s).0, b'E');
        service.close();
    }
}

#[test]
fn startup_real_dual_listener_shutdown_closes_pending_and_authenticated_clients() {
    struct Driver;
    impl crate::server::ServerDriver for Driver {
        fn name(&self) -> &str {
            "tidb"
        }
    }
    struct Domain;
    impl crate::server::Domain for Domain {
        fn server_id(&self) -> u64 {
            1
        }
        fn start_timestamp(&self) -> i64 {
            1
        }
    }
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let server = crate::server::Server::new_test(
        crate::server::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            postgres_port: Some(0),
            status: crate::server::StatusConfig {
                report_status: false,
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(Driver),
    );
    server
        .set_connection_runtime(driver, Arc::new(CanonicalConnectionDomain::new(domain)))
        .unwrap();
    server.run(Arc::new(Domain)).unwrap();
    let addr = server.postgres_listener_addr().unwrap();
    let (mut authenticated, _) = authenticated(addr);
    let mut pending = TcpStream::connect(addr).unwrap();
    pending
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    // TCP connect can complete while the socket is still in the listener's
    // backlog. Confirm acceptance before asserting graceful worker shutdown;
    // closing an unaccepted backlog socket may legitimately send a TCP reset.
    pending.write_all(&8u32.to_be_bytes()).unwrap();
    pending.write_all(&80877103u32.to_be_bytes()).unwrap();
    let mut ssl_response = [0];
    pending.read_exact(&mut ssl_response).unwrap();
    assert_eq!(ssl_response, [b'N']); // Still waiting for the actual startup packet.
    let mut mysql = TcpStream::connect(server.listener_addr().unwrap()).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut mysql_header = [0; 4];
    mysql.read_exact(&mut mysql_header).unwrap();
    assert_eq!(mysql_header[3], 0); // MySQL listener still emits its normal initial handshake.
    server.close();
    let mut eof = [0];
    assert_eq!(authenticated.read(&mut eof).unwrap(), 0);
    assert_eq!(pending.read(&mut eof).unwrap(), 0);
    assert!(server.postgres_listener_addr().is_none());
    assert!(TcpStream::connect(addr).is_err());
}

/// Exercise recovery on the wire and observe ownership after disconnect/shutdown.
#[test]
fn catalog_error_recovery_and_cleanup() {
    fn select_one(socket: &mut TcpStream) {
        send(socket, b'Q', b"SELECT 1\0");
        assert_eq!(message(socket).0, b'T');
        assert_eq!(message(socket), (b'D', vec![0, 1, 0, 0, 0, 1, b'1']));
        assert_eq!(message(socket), (b'C', b"SELECT 1\0".to_vec()));
        assert_eq!(message(socket), (b'Z', b"I".to_vec()));
    }
    fn assert_error(socket: &mut TcpStream, state: &str) {
        let (tag, body) = message(socket);
        assert_eq!(tag, b'E');
        let field = [b"C", state.as_bytes(), b"\0"].concat();
        assert!(
            body.windows(field.len()).any(|part| part == field),
            "{body:?}"
        );
    }
    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !predicate() {
            assert!(
                std::time::Instant::now() < deadline,
                "resources were not released"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let service = PgService::start(
        listener,
        Arc::new(ConcreteSessionDriver::new_for_test(
            domain.clone(),
            BootstrapAuthMode::InsecureRootOnly,
        )),
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let (mut socket, key) = authenticated(addr);
    // The canonical malformed-input syntax gate can take over seven seconds
    // on a cold run. Keep a bounded read while allowing its 42601 response;
    // resource cleanup deadlines and all protocol assertions stay unchanged.
    socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();

    let pid = u32::from_be_bytes(key[..4].try_into().unwrap());
    let context = service.with_query(pid, Arc::downgrade).unwrap();
    let (mut unaffected, _) = authenticated(addr);
    for (sql, state) in [
        ("SELECT oid FROM pg_catalog.pg_missing", "42P01"),
        (
            "SELECT oid FROM pg_catalog.pg_namespace GROUP BY oid",
            "0A000",
        ),
        ("SELECT (", "42601"),
    ] {
        send(&mut socket, b'Q', &[sql.as_bytes(), b"\0"].concat());
        assert_error(&mut socket, state);
        assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
        select_one(&mut socket);
        select_one(&mut unaffected);
    }
    // Parse fails; queued Query/Execute are ignored until Sync, with no output.
    send(
        &mut socket,
        b'P',
        b"bad\0SELECT oid FROM pg_catalog.pg_missing\0\0\0",
    );
    assert_error(&mut socket, "42P01");
    send(&mut socket, b'Q', b"SELECT 99\0");
    send(&mut socket, b'E', b"missing\0\0\0\0\0");
    send(&mut socket, b'S', b"");
    assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
    select_one(&mut socket);
    // A catalog portal is valid at Parse/Bind; Execute errors on a negative limit.
    send(
        &mut socket,
        b'P',
        b"catalog\0SELECT oid FROM pg_catalog.pg_namespace\0\0\0",
    );
    assert_eq!(message(&mut socket), (b'1', vec![]));
    send(&mut socket, b'B', b"portal\0catalog\0\0\0\0\0\0\0");
    assert_eq!(message(&mut socket), (b'2', vec![]));
    send(&mut socket, b'E', b"portal\0\xff\xff\xff\xff");
    assert_error(&mut socket, "08P01");
    send(&mut socket, b'Q', b"SELECT 99\0");
    send(&mut socket, b'S', b"");
    assert_eq!(message(&mut socket), (b'Z', b"I".to_vec()));
    select_one(&mut socket);
    drop(socket);
    wait_until(|| {
        context.upgrade().is_none()
            && service.resource_counts().0 == 1
            && service.resource_counts().1 == 1
    });
    // Partial startup and authenticated frames terminate only their own worker.
    let mut partial = TcpStream::connect(addr).unwrap();
    partial.write_all(&[0, 0]).unwrap();
    drop(partial);
    for _ in 0..12 {
        let (mut client, key) = authenticated(addr);
        let pid = u32::from_be_bytes(key[..4].try_into().unwrap());
        let context = service.with_query(pid, Arc::downgrade).unwrap();
        client.write_all(&[b'Q', 0, 0, 0, 20, b'S']).unwrap();
        drop(client);
        wait_until(|| {
            context.upgrade().is_none()
                && service.resource_counts().0 == 1
                && service.resource_counts().1 == 1
        });
        select_one(&mut unaffected);
    }
    // Close interrupts an accepted client still waiting for a startup body.
    let mut pending = TcpStream::connect(addr).unwrap();
    pending
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    pending.write_all(&8u32.to_be_bytes()).unwrap();
    pending.write_all(&80877103u32.to_be_bytes()).unwrap();
    let mut byte = [0];
    pending.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [b'N']);
    service.close();
    service.close(); // Idempotent shutdown.
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(unaffected.read(&mut byte).unwrap(), 0);
    assert_eq!(pending.read(&mut byte).unwrap(), 0);
    assert!(TcpStream::connect(addr).is_err());
}
