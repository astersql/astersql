// Copyright 2026 AsterSQL.
// Copyright 2015 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::net::{Shutdown, SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};
use std::{
    io::{Read, Write},
    mem,
};

use rustls::{ServerConnection, StreamOwned};

use astersql_domain::Domain;
use astersql_server_internal_util::probe_tcp_stream_alive;
use astersql_session::runtime::{
    CONCRETE_NULL_VALUE, CanonicalSessionFactory, ConcretePreparedArgument, ConcreteProtocolState,
    ConcreteResultField, ConcreteSession, SplitSQLStatementsWithDialect,
};
use astersql_session_sessmgr::Manager as SessionManager;
use astersql_util_sqlkiller::sqlkiller::{QueryInterrupted, SQLKiller};

use crate::conn::{
    AUTH_NATIVE_PASSWORD, AuthRequest, CancellationToken, ColumnInfo, Command,
    CompressionAlgorithm, ConnError, ConnResult, ConnectionAliveProbe, ConnectionDomain, PacketIo,
    PgCopyOutDescriptor, PgSqlFunctionCommand, PreparedMetadata, QueryResult, ResponseLifecycle,
    SessionDriver, SessionProcessSnapshot, SessionState, TiDBContext, TlsState, Value,
};
use crate::server::{Domain as ServerDomain, ServerDriver};

const MYSQL_TYPE_VAR_STRING: u8 = 0xfd;
const DEFAULT_COLUMN_LENGTH: u32 = 1024;

fn packet_error(error: impl ToString) -> ConnError {
    ConnError::Io(error.to_string())
}

/// Finish the local write side even when a peer half-close makes `Both`
/// report `NotConnected` (notably on macOS). PacketIO retains a cloned read
/// descriptor, so relying on descriptor drop would delay the peer's EOF.
fn shutdown_tcp(stream: &TcpStream) -> std::io::Result<()> {
    match stream.shutdown(Shutdown::Both) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {
            match stream.shutdown(Shutdown::Write) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotConnected => Ok(()),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// TCP transport for the existing MySQL packet codec.
pub struct TcpPacketIo {
    stream: TcpStream,
    packet: astersql_server_internal::PacketIO,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    tls_stream: Option<Arc<Mutex<StreamOwned<ServerConnection, TcpStream>>>>,
    peer_addr: Option<SocketAddr>,
    proxy_protocol: Option<(String, bool, Duration)>,
    proxy_protocol_checked: bool,
    alive: bool,
    closed: bool,
}

impl TcpPacketIo {
    pub fn new(stream: TcpStream, max_allowed_packet: u64) -> ConnResult<Self> {
        Self::new_with_options(stream, max_allowed_packet, None, None, None)
    }

    pub fn new_with_options(
        stream: TcpStream,
        max_allowed_packet: u64,
        tls_config: Option<Arc<rustls::ServerConfig>>,
        peer_addr: Option<SocketAddr>,
        proxy_protocol: Option<(String, bool, Duration)>,
    ) -> ConnResult<Self> {
        let reader = stream.try_clone().map_err(packet_error)?;
        Ok(Self {
            stream,
            packet: astersql_server_internal::PacketIO::new_packet_io(
                Box::new(reader),
                max_allowed_packet,
            ),
            tls_config,
            tls_stream: None,
            peer_addr,
            proxy_protocol,
            proxy_protocol_checked: false,
            alive: true,
            closed: false,
        })
    }

    fn address_parts(address: SocketAddr) -> (String, String) {
        (address.ip().to_string(), address.port().to_string())
    }

    fn fail<T>(&mut self, error: impl ToString) -> ConnResult<T> {
        self.alive = false;
        Err(packet_error(error))
    }
}

impl PacketIo for TcpPacketIo {
    fn read_packet(&mut self) -> ConnResult<Vec<u8>> {
        if !self.proxy_protocol_checked {
            self.proxy_protocol_checked = true;
            if let Some((networks, fallbackable, timeout)) = &self.proxy_protocol {
                let peer = self.stream.peer_addr().map_err(packet_error)?;
                self.peer_addr = crate::server::proxy_source_addr(
                    &mut self.stream,
                    peer,
                    networks,
                    *fallbackable,
                    *timeout,
                )
                .map_err(packet_error)?;
            }
        }
        match self.packet.read_packet() {
            Ok(packet) => Ok(packet),
            Err(error) => self.fail(error),
        }
    }

    fn write_packet(&mut self, payload: &[u8]) -> ConnResult<()> {
        let mut packet = vec![0_u8; 4];
        packet.extend_from_slice(payload);
        self.packet.write_packet(&mut packet).map_err(packet_error)
    }

    fn flush(&mut self) -> ConnResult<()> {
        self.packet.flush().map_err(packet_error)?;
        let encoded = self.packet.take_written_data();
        let result = if let Some(stream) = &self.tls_stream {
            stream
                .lock()
                .map_err(|_| std::io::Error::other("TLS stream lock poisoned"))
                .and_then(|mut stream| stream.write_all(&encoded).and_then(|_| stream.flush()))
        } else {
            self.stream
                .write_all(&encoded)
                .and_then(|_| self.stream.flush())
        };
        if let Err(error) = result {
            return self.fail(error);
        }
        Ok(())
    }

    fn reset_sequence(&mut self) {
        self.packet.reset_sequence();
    }

    fn set_read_timeout(&mut self, timeout: Duration) -> ConnResult<()> {
        let timeout = (!timeout.is_zero()).then_some(timeout);
        self.stream
            .set_read_timeout(timeout)
            .map_err(packet_error)?;
        self.packet.set_read_timeout(timeout.unwrap_or_default());
        Ok(())
    }

    fn set_compression(&mut self, algorithm: CompressionAlgorithm, zstd_level: i32) {
        let result = match algorithm {
            CompressionAlgorithm::None => Ok(()),
            CompressionAlgorithm::Zlib => self
                .packet
                .set_compression_algorithm(astersql_server_internal::COMPRESSION_ZLIB),
            CompressionAlgorithm::Zstd => {
                self.packet.set_zstd_level(zstd_level);
                self.packet
                    .set_compression_algorithm(astersql_server_internal::COMPRESSION_ZSTD)
            }
        };
        if result.is_err() {
            self.alive = false;
        }
    }

    fn upgrade_to_tls(&mut self) -> ConnResult<TlsState> {
        let config = self.tls_config.take().ok_or_else(|| {
            ConnError::Session("SQL TLS is not configured for this listener".to_owned())
        })?;
        let mut connection = ServerConnection::new(config).map_err(packet_error)?;
        let mut stream = self.stream.try_clone().map_err(packet_error)?;
        while connection.is_handshaking() {
            connection.complete_io(&mut stream).map_err(packet_error)?;
        }
        let version = connection
            .protocol_version()
            .map(u16::from)
            .unwrap_or_default();
        let cipher_suite = connection
            .negotiated_cipher_suite()
            .map(|suite| u16::from(suite.suite()))
            .unwrap_or_default();
        let shared = Arc::new(Mutex::new(StreamOwned::new(connection, stream)));
        self.packet
            .set_buffered_read_conn(Box::new(SharedTlsReader(Arc::clone(&shared))));
        self.tls_stream = Some(shared);
        Ok(TlsState {
            version,
            cipher_suite,
        })
    }

    fn peer_addr(&self) -> ConnResult<(String, String)> {
        self.peer_addr
            .map(Ok)
            .unwrap_or_else(|| self.stream.peer_addr())
            .map(Self::address_parts)
            .map_err(packet_error)
    }

    fn local_addr(&self) -> ConnResult<(String, String)> {
        self.stream
            .local_addr()
            .map(Self::address_parts)
            .map_err(packet_error)
    }

    fn connection_alive(&self) -> bool {
        self.alive
    }

    fn connection_alive_probe(&self) -> Option<ConnectionAliveProbe> {
        let stream = self.stream.try_clone().ok()?;
        Some(Arc::new(move || probe_tcp_stream_alive(&stream) != 0))
    }

    fn close_handle(&self) -> Option<crate::conn::PacketCloseHandle> {
        let stream = self.stream.try_clone().ok()?;
        Some(Arc::new(move || {
            let _ = shutdown_tcp(&stream);
        }))
    }

    fn close(&mut self) -> ConnResult<()> {
        self.alive = false;
        if mem::replace(&mut self.closed, true) {
            return Ok(());
        }
        shutdown_tcp(&self.stream).map_err(packet_error)
    }
}

struct SharedTlsReader(Arc<Mutex<StreamOwned<ServerConnection, TcpStream>>>);

impl Read for SharedTlsReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("TLS stream lock poisoned"))?
            .read(buffer)
    }
}

/// Unix-domain transport for the MySQL packet codec.
#[cfg(unix)]
pub struct UnixPacketIo {
    stream: UnixStream,
    packet: astersql_server_internal::PacketIO,
    alive: bool,
    closed: bool,
}

#[cfg(unix)]
impl UnixPacketIo {
    pub fn new(stream: UnixStream, max_allowed_packet: u64) -> ConnResult<Self> {
        let reader = stream.try_clone().map_err(packet_error)?;
        Ok(Self {
            stream,
            packet: astersql_server_internal::PacketIO::new_packet_io(
                Box::new(reader),
                max_allowed_packet,
            ),
            alive: true,
            closed: false,
        })
    }

    fn fail<T>(&mut self, error: impl ToString) -> ConnResult<T> {
        self.alive = false;
        Err(packet_error(error))
    }
}

#[cfg(unix)]
impl PacketIo for UnixPacketIo {
    fn read_packet(&mut self) -> ConnResult<Vec<u8>> {
        match self.packet.read_packet() {
            Ok(packet) => Ok(packet),
            Err(error) => self.fail(error),
        }
    }

    fn write_packet(&mut self, payload: &[u8]) -> ConnResult<()> {
        let mut packet = vec![0_u8; 4];
        packet.extend_from_slice(payload);
        self.packet.write_packet(&mut packet).map_err(packet_error)
    }

    fn flush(&mut self) -> ConnResult<()> {
        self.packet.flush().map_err(packet_error)?;
        let encoded = self.packet.take_written_data();
        if let Err(error) = self
            .stream
            .write_all(&encoded)
            .and_then(|_| self.stream.flush())
        {
            return self.fail(error);
        }
        Ok(())
    }

    fn reset_sequence(&mut self) {
        self.packet.reset_sequence();
    }

    fn set_read_timeout(&mut self, timeout: Duration) -> ConnResult<()> {
        let timeout = (!timeout.is_zero()).then_some(timeout);
        self.stream
            .set_read_timeout(timeout)
            .map_err(packet_error)?;
        self.packet.set_read_timeout(timeout.unwrap_or_default());
        Ok(())
    }

    fn set_compression(&mut self, algorithm: CompressionAlgorithm, zstd_level: i32) {
        let result = match algorithm {
            CompressionAlgorithm::None => Ok(()),
            CompressionAlgorithm::Zlib => self
                .packet
                .set_compression_algorithm(astersql_server_internal::COMPRESSION_ZLIB),
            CompressionAlgorithm::Zstd => {
                self.packet.set_zstd_level(zstd_level);
                self.packet
                    .set_compression_algorithm(astersql_server_internal::COMPRESSION_ZSTD)
            }
        };
        if result.is_err() {
            self.alive = false;
        }
    }

    fn upgrade_to_tls(&mut self) -> ConnResult<TlsState> {
        Err(ConnError::Session(
            "SQL TLS is not configured for this listener".to_owned(),
        ))
    }

    fn peer_addr(&self) -> ConnResult<(String, String)> {
        Ok(("localhost".to_owned(), String::new()))
    }

    fn remote_addr(&self) -> ConnResult<String> {
        self.stream
            .peer_addr()
            .map(|address| {
                address
                    .as_pathname()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .map_err(packet_error)
    }

    fn local_addr(&self) -> ConnResult<(String, String)> {
        Ok(("localhost".to_owned(), String::new()))
    }

    fn connection_alive(&self) -> bool {
        self.alive
    }

    fn close_handle(&self) -> Option<crate::conn::PacketCloseHandle> {
        let stream = self.stream.try_clone().ok()?;
        Some(Arc::new(move || {
            let _ = stream.shutdown(Shutdown::Both);
        }))
    }

    fn close(&mut self) -> ConnResult<()> {
        self.alive = false;
        if mem::replace(&mut self.closed, true) {
            return Ok(());
        }
        match self.stream.shutdown(Shutdown::Both) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotConnected => Ok(()),
            Err(error) => Err(packet_error(error)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootstrapAuthMode {
    InsecureRootOnly,
    /// Bootstrap root plus verification of real native accounts (including empty-password accounts).
    BootstrapRootAndNativeAccounts,
    /// Disable native bootstrap authentication. PG may still verify shared SCRAM credentials.
    SecureUnsupported,
}

pub struct CanonicalConnectionDomain {
    domain: Arc<Domain>,
}

/// canonical Domain 在 Server 生命周期接口上的只读适配。
pub struct CanonicalServerDomain {
    domain: Arc<Domain>,
    start_timestamp: i64,
    extract_runtime: Arc<crate::extract_runtime::CanonicalExtractRuntime>,
}

impl CanonicalServerDomain {
    pub fn new(domain: Arc<Domain>) -> Self {
        let start_timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        Self {
            extract_runtime: Arc::new(crate::extract_runtime::CanonicalExtractRuntime::new(
                Arc::clone(&domain),
            )),
            domain,
            start_timestamp,
        }
    }

    pub fn domain(&self) -> &Arc<Domain> {
        &self.domain
    }
}

struct ServingAutoIdStore {
    store: Arc<dyn astersql_meta_autoid::IdStore>,
    uuid: String,
    namespace: String,
    keyspace_id: u32,
}

impl astersql_meta_autoid::IdStore for ServingAutoIdStore {
    fn run_in_transaction(
        &self,
        operation: &mut dyn FnMut(
            &mut dyn astersql_meta_autoid::IdTransaction,
        ) -> astersql_meta_autoid::Result<()>,
    ) -> astersql_meta_autoid::Result<()> {
        self.store.run_in_transaction(operation)
    }
}

impl astersql_autoid_service::AutoIdStorage for ServingAutoIdStore {
    fn uuid(&self) -> &str {
        &self.uuid
    }
    fn keyspace_id(&self) -> u32 {
        self.keyspace_id
    }
    fn etcd_namespace(&self) -> String {
        self.namespace.clone()
    }
}

impl ServerDomain for CanonicalServerDomain {
    fn auto_id_backend(&self) -> Option<crate::server::AutoIdBackend> {
        let syncer = self.domain.server_info_syncer()?;
        let client = syncer.lock().unwrap().etcdCli.clone()?;
        let (endpoints, options, namespace) = client.auto_id_connection()?;
        // TiKV's cached namespace is /keyspaces/tidb/<numeric ID>. Avoid a
        // second PD metadata lookup while shutdown is waiting for startup.
        let (namespace, keyspace_id) = if namespace.is_empty() {
            (String::new(), u32::MAX)
        } else {
            let prefix = namespace.trim_end_matches('/');
            (
                format!("{prefix}/"),
                prefix.rsplit('/').next()?.parse().ok()?,
            )
        };
        Some(crate::server::AutoIdBackend {
            endpoints,
            options,
            store: Arc::new(ServingAutoIdStore {
                store: self.domain.auto_id_store(),
                uuid: self.domain.storage().with_storage(|storage| storage.UUID()),
                namespace,
                keyspace_id,
            }),
        })
    }

    fn local_ddl_id(&self) -> String {
        self.domain
            .ddl()
            .map_or_else(String::new, |ddl| ddl.local_id())
    }

    fn active_jobs_domain(&self) -> Option<&astersql_domain::Domain> {
        Some(self.domain.as_ref())
    }

    fn dxf_history_available(&self) -> bool {
        self.domain.storage().with_storage(astersql_kv::IsSystemKS)
    }

    fn list_dxf_history(
        &self,
        page_size: i32,
        page_token: i64,
        keyspace: &str,
    ) -> Option<Result<serde_json::Value, String>> {
        Some((|| {
            let session = ConcreteSession::new(self.domain.clone());
            let manager = session
                .ImportTaskManager()
                .map_err(|error| error.to_string())?;
            let page = manager
                .ListHistoryTasks((), page_size, page_token, keyspace.to_owned())
                .map_err(|error| error.to_string())?;
            let timestamp = |value: SystemTime| {
                if value == std::time::UNIX_EPOCH {
                    "0001-01-01T00:00:00Z".to_owned()
                } else {
                    chrono::DateTime::<chrono::Local>::from(value)
                        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
                }
            };
            let items: Vec<_> = page.Items.into_iter().map(|item| {
                let base = item.TaskBase;
                serde_json::json!({
                    "ID": base.ID, "Key": base.Key, "Type": base.Type,
                    "State": base.State, "Step": base.Step, "Priority": base.Priority,
                    "RequiredSlots": base.RequiredSlots, "CreateTime": timestamp(base.CreateTime),
                    "TargetScope": base.TargetScope, "MaxNodeCount": base.MaxNodeCount,
                    "ExtraParams": base.ExtraParams, "Keyspace": base.Keyspace,
                    "ErrorCode": item.ErrorCode, "ErrorCategory": item.ErrorCategory,
                    "StartTime": timestamp(item.StartTime), "StateUpdateTime": timestamp(item.StateUpdateTime),
                    "EndTime": timestamp(item.EndTime),
                })
            }).collect();
            Ok(serde_json::json!({"Items": items, "HasMore": page.HasMore,
                "NextPageToken": page.NextPageToken, "ApproxTotalCount": page.ApproxTotalCount}))
        })())
    }

    fn extract_runtime(
        &self,
    ) -> Option<Arc<dyn astersql_server_handler_extractorhandler::extractor::ExtractRuntime>> {
        Some(self.extract_runtime.clone())
    }

    fn schema_snapshot(&self) -> Option<astersql_infoschema::SchemaRef> {
        Some(self.domain.info_schema())
    }

    fn reload_schema(&self) -> Result<(), String> {
        self.domain
            .reload()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn global_system_variable(&self, name: &str) -> Result<String, String> {
        Ok(self
            .domain
            .global_system_variable(name)
            .unwrap_or_else(|| astersql_sessionctx_vardef::On.to_owned()))
    }

    fn global_system_variables(&self) -> std::collections::BTreeMap<String, String> {
        self.domain.global_system_variables()
    }

    fn keyspace_identity(&self) -> (String, u32) {
        self.domain.storage().with_storage(|storage| {
            (
                storage.GetKeyspace(),
                storage.DDLKeyspaceID().unwrap_or_default(),
            )
        })
    }

    fn region_cache_store_identity(&self) -> Option<(String, u64)> {
        self.domain
            .storage()
            .with_storage(|storage| Some((storage.GetKeyspace(), storage.GetClusterID())))
    }

    fn publish_tiflash_replica_report(
        &self,
        table_id: i64,
        region_count: u64,
        flash_region_count: u64,
    ) -> Result<(), String> {
        if region_count == 0 || flash_region_count > region_count {
            return Err("invalid TiFlash region counts".into());
        }
        let schema = self.domain.info_schema();
        let table = schema
            .TableByID(table_id)
            .ok_or_else(|| format!("table {table_id} not found"))?;
        let database = schema
            .AllSchemas()
            .into_iter()
            .find(|database| {
                schema
                    .SchemaTableInfos(&database.name)
                    .is_ok_and(|tables| tables.iter().any(|candidate| candidate.id == table_id))
            })
            .ok_or_else(|| format!("schema for table {table_id} not found"))?;
        self.domain
            .publish_tiflash_replica_progress(
                &database.name.lower,
                &table.Meta().name.lower,
                table_id,
                flash_region_count as f64 / region_count as f64,
            )
            .map_err(|error| error.to_string())
    }

    fn server_id(&self) -> u64 {
        self.domain.server_id()
    }

    fn start_timestamp(&self) -> i64 {
        self.start_timestamp
    }

    fn system_process_list(
        &self,
    ) -> std::collections::HashMap<u64, Arc<astersql_session_sessmgr::ProcessInfo>> {
        self.domain
            .sys_processes()
            .process_list()
            .into_iter()
            .map(|(id, process)| {
                let command = astersql_parser_mysql::r#const::Command2Str
                    .iter()
                    .find_map(|&(value, name)| (name == process.command).then_some(value))
                    .unwrap_or(astersql_parser_mysql::r#const::ComSleep);
                (
                    id,
                    Arc::new(astersql_session_sessmgr::ProcessInfo {
                        Time: SystemTime::now(),
                        User: process.user,
                        DB: process.database,
                        Info: process.sql,
                        ID: process.id,
                        Command: command,
                        ..Default::default()
                    }),
                )
            })
            .collect()
    }

    fn kill_system_process(&self, connection_id: u64) {
        let _ = self.domain.sys_processes().kill(connection_id);
    }
}

/// canonical tidb-server 的 ServerDriver 标识。
pub struct CanonicalServerDriver;

impl ServerDriver for CanonicalServerDriver {
    fn name(&self) -> &str {
        "tidb"
    }
}

impl CanonicalConnectionDomain {
    pub fn new(domain: Arc<Domain>) -> Self {
        Self { domain }
    }

    pub fn domain(&self) -> &Arc<Domain> {
        &self.domain
    }
}

impl ConnectionDomain for CanonicalConnectionDomain {
    fn next_connection_id(&self) -> u64 {
        self.domain.next_connection_id()
    }

    fn release_connection_id(&self, connection_id: u64) {
        self.domain.release_connection_id(connection_id);
    }
}

pub struct ConcreteSessionDriver {
    #[cfg(test)]
    pub(crate) function_registry:
        Option<Arc<astersql_expression::formal_registry::FunctionClassRegistry>>,
    domain: Arc<Domain>,
    auth_mode: BootstrapAuthMode,
    session_manager: RwLock<Option<Weak<dyn SessionManager>>>,
}

impl ConcreteSessionDriver {
    pub fn new(factory: Arc<CanonicalSessionFactory>, auth_mode: BootstrapAuthMode) -> Self {
        Self {
            #[cfg(test)]
            function_registry: None,
            domain: Arc::clone(factory.domain()),
            auth_mode,
            session_manager: RwLock::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(domain: Arc<Domain>, auth_mode: BootstrapAuthMode) -> Self {
        Self {
            #[cfg(test)]
            function_registry: None,
            domain,
            auth_mode,
            session_manager: RwLock::new(None),
        }
    }

    /// 使用已初始化的 canonical Domain 装配驱动，供嵌入式入口与集成测试复用。
    pub fn from_initialized_domain(domain: Arc<Domain>, auth_mode: BootstrapAuthMode) -> Self {
        Self {
            #[cfg(test)]
            function_registry: None,
            domain,
            auth_mode,
            session_manager: RwLock::new(None),
        }
    }

    pub fn domain(&self) -> &Arc<Domain> {
        &self.domain
    }
}

impl SessionDriver for ConcreteSessionDriver {
    fn open_ctx(
        &self,
        connection_id: u64,
        capability: u32,
        collation: u8,
        database: &str,
        tls_state: Option<&TlsState>,
    ) -> ConnResult<Arc<dyn TiDBContext>> {
        self.open_ctx_with_dialect(
            connection_id,
            capability,
            collation,
            database,
            tls_state,
            astersql_parser_ast::SqlDialect::MySQL,
        )
    }

    fn open_ctx_with_dialect(
        &self,
        connection_id: u64,
        capability: u32,
        collation: u8,
        database: &str,
        tls_state: Option<&TlsState>,
        dialect: astersql_parser_ast::SqlDialect,
    ) -> ConnResult<Arc<dyn TiDBContext>> {
        astersql_expression::install_extension_function_hooks();
        let (request_tx, request_rx) = mpsc::channel();
        let request_tx = Arc::new(request_tx);
        let (init_tx, init_rx) = mpsc::sync_channel(1);
        let domain = Arc::clone(&self.domain);
        let database = database.to_owned();
        let session_manager = self
            .session_manager
            .read()
            .map_err(|_| ConnError::Poisoned("session manager"))?
            .clone();
        #[cfg(test)]
        let function_registry = self.function_registry.clone();
        let result_sender = Arc::downgrade(&request_tx);
        let pg_result_tracker: Arc<
            Mutex<Option<Arc<crate::pg_result::PgResultMaterializationTracker>>>,
        > = Arc::new(Mutex::new(None));
        let worker_pg_result_tracker = Arc::clone(&pg_result_tracker);
        let worker = thread::Builder::new()
            .name(format!("sql-session-{connection_id}"))
            .spawn(move || {
                let run = move || {
                    run_session_worker(
                        domain,
                        dialect,
                        connection_id,
                        capability,
                        collation,
                        database,
                        session_manager,
                        init_tx,
                        request_rx,
                        result_sender,
                        worker_pg_result_tracker,
                    )
                };
                #[cfg(test)]
                if let Some(registry) = function_registry {
                    return astersql_expression::formal_registry::with_function_registry(
                        registry, run,
                    );
                }
                run();
            })
            .map_err(packet_error)?;
        let (cancellation, transaction_mdl) = match init_rx.recv().map_err(packet_error)? {
            Ok(cancellation) => cancellation,
            Err(error) => {
                let _ = worker.join();
                return Err(error);
            }
        };
        Ok(Arc::new(ConcreteTiDBContext {
            dialect,
            domain: Arc::clone(&self.domain),
            requests: Mutex::new(Some(request_tx)),
            worker: Mutex::new(Some(worker)),
            auth_mode: self.auth_mode,
            tls_state: tls_state.cloned(),
            state: Mutex::new(SessionState {
                status: 0x0002,
                resource_group: "default".to_owned(),
                ..SessionState::default()
            }),
            connection_status: AtomicI32::new(0),
            pg_connection_admin: AtomicBool::new(false),
            compression: Mutex::new((CompressionAlgorithm::None, 0)),
            process_info: Mutex::new(SessionProcessSnapshot {
                sql: String::new(),
                command: astersql_parser_mysql::r#const::ComSleep,
                start_time: SystemTime::now(),
            }),
            last_statement: Mutex::new(String::new()),
            cancellation,
            transaction_mdl,
            pg_result_tracker,
            cancel_requested: AtomicBool::new(false),
            in_multi_statements: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }))
    }

    fn set_session_manager(&self, manager: Weak<dyn SessionManager>) {
        if let Some(manager) = manager.upgrade() {
            let coordinator: Arc<dyn astersql_session_sessmgr::InfoSchemaCoordinator> = manager;
            self.domain
                .set_schema_coordinator(Arc::downgrade(&coordinator));
        }
        *self
            .session_manager
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(manager);
    }
}

struct ConcreteTiDBContext {
    dialect: astersql_parser_ast::SqlDialect,
    domain: Arc<Domain>,
    requests: Mutex<Option<Arc<mpsc::Sender<SessionRequest>>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    auth_mode: BootstrapAuthMode,
    tls_state: Option<TlsState>,
    state: Mutex<SessionState>,
    connection_status: AtomicI32,
    pg_connection_admin: AtomicBool,
    compression: Mutex<(CompressionAlgorithm, i32)>,
    process_info: Mutex<SessionProcessSnapshot>,
    last_statement: Mutex<String>,
    cancellation: Arc<SQLKiller>,
    transaction_mdl: Arc<astersql_session_sessmgr::TransactionMDL>,
    pg_result_tracker: Arc<Mutex<Option<Arc<crate::pg_result::PgResultMaterializationTracker>>>>,
    cancel_requested: AtomicBool,
    in_multi_statements: AtomicBool,
    closed: AtomicBool,
}

pub(crate) enum SessionRequest {
    AllowsTiFlashFallback {
        response: mpsc::SyncSender<bool>,
    },
    SetTiFlashFallbackActive {
        active: bool,
        response: mpsc::SyncSender<()>,
    },
    CaptureMysqlBatchWarnings {
        preceding_sql: String,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    AppendMysqlRetryWarnings {
        include_batch_warnings: bool,
        execution_error: Option<(u16, String)>,
        timeout: Option<String>,
        response: mpsc::SyncSender<u16>,
    },
    #[cfg(test)]
    SetStmtRetryFault {
        operation: &'static str,
        timeouts: Vec<usize>,
        errors: Vec<usize>,
        response: mpsc::SyncSender<()>,
    },
    #[cfg(test)]
    TiFlashEnabled {
        response: mpsc::SyncSender<bool>,
    },
    SplitRegisteredSQL {
        sql: String,
        response: mpsc::SyncSender<ConnResult<Vec<String>>>,
    },
    PgRegisterExtension {
        schema: String,
        arguments: Vec<u32>,
        result: u32,
        implementation: String,
        definition: Arc<astersql_extension::FunctionDef>,
        response: mpsc::SyncSender<ConnResult<i64>>,
    },
    PgUnregisterExtension {
        oid: i64,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgSessionIdentity {
        response: mpsc::SyncSender<ConnResult<(String, String)>>,
    },
    PgSetRole {
        role: Option<String>,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgRoleAdministrator {
        response: mpsc::SyncSender<bool>,
    },
    PgRoleFacts {
        response: mpsc::SyncSender<ConnResult<Vec<astersql_session::runtime::PgRoleFact>>>,
    },
    PgRoleCommand {
        command: astersql_session::runtime::PgRoleCommand,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgSchemaPrivileges {
        command: astersql_session::runtime::PgSchemaCommand,
        response: mpsc::SyncSender<ConnResult<Option<(&'static str, String)>>>,
    },
    PgDatabaseFacts {
        command: Option<astersql_session::runtime::PgDatabaseCommand>,
        response: mpsc::SyncSender<ConnResult<Vec<astersql_session::runtime::PgDatabaseFact>>>,
    },
    PgScramCredentials {
        user: String,
        peer_host: String,
        tls_state: Option<astersql_privilege_privileges::TlsConnectionState>,
        response: mpsc::SyncSender<Option<astersql_privilege_privileges::PgScramCredentials>>,
    },
    VerifyNativeAccount {
        request: AuthRequest,
        response: mpsc::SyncSender<ConnResult<astersql_privilege_privileges::VerificationInfo>>,
    },
    CatalogSchemaSnapshot {
        response: mpsc::SyncSender<astersql_infoschema::SchemaRef>,
    },
    PgActiveXids {
        response: mpsc::SyncSender<ConnResult<Vec<u32>>>,
    },
    PgAgeReference {
        response: mpsc::SyncSender<ConnResult<u32>>,
    },
    PgReleaseXid {
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgTransactionXid {
        response: mpsc::SyncSender<ConnResult<u32>>,
    },
    PgSqlFunctionDdl {
        schema: Option<String>,
        name: String,
        command: PgSqlFunctionCommand,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgSequence {
        command: astersql_session::runtime::PgSequenceCommand,
        response: mpsc::SyncSender<ConnResult<Option<i64>>>,
    },
    PgLocalTemporaryModels {
        response: mpsc::SyncSender<Vec<astersql_meta_model::TableInfo>>,
    },
    PgStandardTableVisible {
        column: Option<String>,
        owner_only: bool,
        constraint_only: bool,
        database: String,
        table: Arc<astersql_meta_model::TableInfo>,
        response: mpsc::SyncSender<ConnResult<bool>>,
    },
    PgInitializeNamespaces {
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgNamespaceFacts {
        response: mpsc::SyncSender<ConnResult<Vec<astersql_session::runtime::PgNamespaceFact>>>,
    },
    PgBindRelation {
        schema: Option<String>,
        name: String,
        create: bool,
        response: mpsc::SyncSender<ConnResult<String>>,
    },
    PgCopyInBegin {
        database: Option<String>,
        schema: Option<String>,
        table: String,
        columns: Option<Vec<(String, bool)>>,
        response: mpsc::SyncSender<ConnResult<astersql_session::runtime::PgCopyInTarget>>,
    },
    PgCopyInPushRows {
        rows: Vec<Vec<Option<String>>>,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgCopyInPushBinaryRows {
        rows: Vec<Vec<Option<Vec<u8>>>>,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgCopyInFinish {
        response: mpsc::SyncSender<(ConnResult<u64>, ConcreteProtocolState)>,
    },
    PgCopyInAbort {
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    PgCopyOutBegin {
        database: Option<String>,
        schema: Option<String>,
        table: String,
        columns: Option<Vec<(String, bool)>>,
        response: mpsc::SyncSender<ConnResult<PgCopyOutDescriptor>>,
    },
    PgCopyOutNextBatch {
        max_rows: usize,
        response: mpsc::SyncSender<ConnResult<Vec<Vec<Value>>>>,
    },
    PgCopyOutClose {
        response: mpsc::SyncSender<ConnResult<()>>,
    },

    PgSchemaPath {
        path: Vec<String>,
        command: Option<astersql_session::runtime::PgSchemaCommand>,
        response: mpsc::SyncSender<ConnResult<Vec<String>>>,
    },
    PgNumericLocale {
        monetary: bool,
        setting: Option<(String, bool)>,
        response: mpsc::SyncSender<ConnResult<String>>,
    },
    PgLcTime {
        setting: Option<(String, bool)>,
        response: mpsc::SyncSender<ConnResult<String>>,
    },
    PgIntervalStyle {
        setting: Option<astersql_types::pg_temporal::PgIntervalSetting>,
        response: mpsc::SyncSender<ConnResult<astersql_types::pg_temporal::PgIntervalStyle>>,
    },
    PgTimestampTzInput {
        text: String,
        response: mpsc::SyncSender<ConnResult<String>>,
    },
    PgDateContext {
        order: Option<astersql_types::pg_temporal::PgDateOrder>,
        response: mpsc::SyncSender<ConnResult<astersql_types::pg_temporal::PgDateContext>>,
    },
    BeginCommand {
        response: mpsc::SyncSender<()>,
    },
    RecordCommandDuration {
        command: Command,
        in_multi_statements: bool,
        duration: Duration,
        response: mpsc::SyncSender<()>,
    },
    ChargeLongData {
        bytes: i64,
        response: mpsc::SyncSender<(bool, u64)>,
    },
    LongDataMemorySnapshot {
        response: mpsc::SyncSender<(i64, i64)>,
    },
    MaxAllowedPacket {
        response: mpsc::SyncSender<u64>,
    },
    UserConnectionQuota {
        response: mpsc::SyncSender<ConnResult<(String, u32)>>,
    },
    UserIdentity {
        response: mpsc::SyncSender<String>,
    },
    BindPgScramIdentity {
        identity: crate::pg_scram::VerifiedScramIdentity,
        response: mpsc::SyncSender<ConnResult<bool>>,
    },
    SetAuthenticatedUser {
        username: String,
        login_host: String,
        authenticated_host: String,
        has_process_privilege: bool,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    Execute {
        statements: Vec<String>,
        response: mpsc::SyncSender<(ConnResult<Vec<QueryResult>>, ConcreteProtocolState)>,
    },
    FieldList {
        table: String,
        wildcard: String,
        response: mpsc::SyncSender<ConnResult<Vec<ColumnInfo>>>,
    },
    Prepare {
        sql: String,
        parameter_oids: Vec<u32>,
        response: mpsc::SyncSender<ConnResult<(PreparedMetadata, ConcreteProtocolState)>>,
    },
    ExecutePrepared {
        statement_id: u32,
        arguments: Vec<crate::conn_stmt::BinaryParam>,
        response: mpsc::SyncSender<ConnResult<QueryResult>>,
    },
    FinishProtocolResponse {
        write_duration: Duration,
        response: mpsc::SyncSender<()>,
    },
    ClosePrepared {
        statement_id: u32,
        response: mpsc::SyncSender<ConnResult<()>>,
    },
    Reset {
        response: mpsc::SyncSender<ConnResult<ConcreteProtocolState>>,
    },
    #[cfg(test)]
    WriteDuration {
        response: mpsc::SyncSender<Duration>,
    },
    #[cfg(test)]
    SetResultFault {
        operation: &'static str,
        at: usize,
        delay: Duration,
        fail: bool,
        response: mpsc::SyncSender<()>,
    },
    #[cfg(test)]
    ResultEvents {
        response: mpsc::SyncSender<Vec<String>>,
    },
    ExecuteLocalInfile {
        sql: String,
        data: Vec<u8>,
        response: mpsc::SyncSender<ConnResult<Vec<QueryResult>>>,
    },
    ExecuteStreaming {
        statements: Vec<String>,
        fallback_batch_warnings: Option<bool>,
        response: mpsc::SyncSender<ConnResult<Vec<QueryResult>>>,
    },
    ExecutePreparedStreaming {
        statement_id: u32,
        arguments: Vec<crate::conn_stmt::BinaryParam>,
        response: mpsc::SyncSender<ConnResult<QueryResult>>,
    },
    ResultOperation {
        id: u64,
        operation: super::protocol_result::Operation,
        response: mpsc::SyncSender<ConnResult<super::protocol_result::OperationResult>>,
    },
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
fn run_session_worker(
    domain: Arc<Domain>,
    dialect: astersql_parser_ast::SqlDialect,
    connection_id: u64,
    capability: u32,
    collation: u8,
    database: String,
    session_manager: Option<Weak<dyn SessionManager>>,
    init: mpsc::SyncSender<
        ConnResult<(
            Arc<SQLKiller>,
            Arc<astersql_session_sessmgr::TransactionMDL>,
        )>,
    >,
    requests: mpsc::Receiver<SessionRequest>,
    result_sender: Weak<mpsc::Sender<SessionRequest>>,
    pg_result_tracker: Arc<Mutex<Option<Arc<crate::pg_result::PgResultMaterializationTracker>>>>,
) {
    let setup = (|| {
        let mut session = ConcreteSession::new_with_dialect(domain, dialect);
        if let Some(manager) = session_manager {
            session.SetSessionManager(manager);
        }
        session
            .configure_connection(connection_id, capability, collation)
            .map_err(|error| ConnError::Session(error.to_string()))?;
        if !database.is_empty() {
            session
                .execute(&format!("USE `{}`", database.replace('`', "``")))
                .map_err(|error| ConnError::Session(error.to_string()))?;
        }
        if dialect == astersql_parser_ast::SqlDialect::PostgreSQL {
            session
                .pg_initialize_standard_schema_with_types(
                    &crate::pg_catalog::builtin_type_identities(),
                )
                .map_err(session_protocol_error)?;
        }
        Ok::<_, ConnError>(session)
    })();
    let mut session = match setup {
        Ok(session) => session,
        Err(error) => {
            let _ = init.send(Err(error));
            return;
        }
    };
    let cancellation = session.cancellation_handle();
    if init
        .send(Ok((cancellation.clone(), session.transaction_mdl())))
        .is_err()
    {
        return;
    }
    let mut results = super::protocol_result::WorkerResults::new(result_sender);
    let mut fallback_read_engines = None;
    let mut mysql_batch_warnings = Vec::new();
    let mut execution_generation: u64 = 0;
    while let Ok(request) = requests.recv() {
        match request {
            SessionRequest::AllowsTiFlashFallback { response } => {
                let allowed = session.WithSessionVars(|vars| {
                    vars.GetSystemVar(astersql_sessionctx_vardef::TiDBAllowFallbackToTiKV)
                        .is_some_and(|value| value == "tiflash")
                });
                let _ = response.send(allowed);
            }
            SessionRequest::SetTiFlashFallbackActive { active, response } => {
                if active {
                    fallback_read_engines = Some(session.begin_protocol_tiflash_fallback());
                } else if let Some(previous) = fallback_read_engines.take() {
                    session.end_protocol_tiflash_fallback(previous);
                }
                let _ = response.send(());
            }
            SessionRequest::CaptureMysqlBatchWarnings {
                preceding_sql,
                response,
            } => {
                let capture = session
                    .mysql_batch_parser_warnings(&preceding_sql)
                    .map(|warnings| mysql_batch_warnings = warnings)
                    .map_err(session_protocol_error);
                let _ = response.send(capture);
            }
            SessionRequest::AppendMysqlRetryWarnings {
                include_batch_warnings,
                execution_error,
                timeout,
                response,
            } => {
                let warnings = if include_batch_warnings {
                    mysql_batch_warnings.as_slice()
                } else {
                    &[]
                };
                let _ = response.send(session.append_mysql_retry_warnings(
                    warnings,
                    execution_error,
                    timeout,
                ));
            }
            #[cfg(test)]
            SessionRequest::SetStmtRetryFault {
                operation,
                timeouts,
                errors,
                response,
            } => {
                results.set_retry_fault(operation, timeouts, errors);
                let _ = response.send(());
            }
            #[cfg(test)]
            SessionRequest::TiFlashEnabled { response } => {
                let enabled = session.WithSessionVars(|vars| {
                    vars.GetIsolationReadEngines()
                        .contains(&astersql_kv::StoreType::TiFlash)
                });
                let _ = response.send(enabled);
            }
            SessionRequest::PgSessionIdentity { response } => {
                let _ = response.send(
                    session
                        .pg_session_identity()
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgSetRole { role, response } => {
                let _ = response.send(
                    session
                        .pg_set_role(role.as_deref())
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgRoleAdministrator { response } => {
                let _ = response.send(session.pg_role_administrator());
            }
            SessionRequest::PgRoleFacts { response } => {
                let _ = response.send(session.pg_role_facts().map_err(session_protocol_error));
            }
            SessionRequest::PgRoleCommand { command, response } => {
                let _ = response.send(
                    session
                        .pg_role_command(&command)
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgSchemaPrivileges { command, response } => {
                let _ = response.send(
                    session
                        .pg_schema_privilege_command(&command)
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgDatabaseFacts { command, response } => {
                let _ = response.send(
                    session
                        .pg_database_facts(command.as_ref())
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgScramCredentials {
                user,
                peer_host,
                tls_state,
                response,
            } => {
                let _ = response.send(session.pg_scram_credentials(&user, &peer_host, tls_state));
            }
            SessionRequest::VerifyNativeAccount { request, response } => {
                if request.identity.plugin == crate::conn::AUTH_TIDB_SESSION_TOKEN {
                    let result = session
                        .verify_session_token(
                            &request.identity.username,
                            &request.identity.hostname,
                            &request.auth_data,
                            request.tls_state.is_some(),
                        )
                        .map_err(|_| ConnError::AccessDenied {
                            user: request.identity.username,
                            host: request.identity.hostname,
                        });
                    let _ = response.send(result);
                    continue;
                }
                let result = session
                    .pg_verify_native_account(
                        &request.identity.username,
                        &request.identity.hostname,
                        &request.auth_data,
                        &request.salt,
                    )
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgActiveXids { response } => {
                let _ = response.send(
                    session
                        .domain()
                        .active_pg_xids()
                        .map_err(|e| ConnError::Session(e.to_string())),
                );
            }
            SessionRequest::PgAgeReference { response } => {
                let _ = response.send(session.pg_age_reference().map_err(session_protocol_error));
            }
            SessionRequest::PgReleaseXid { response } => {
                let _ = response.send(session.pg_release_xid().map_err(session_protocol_error));
            }
            SessionRequest::PgTransactionXid { response } => {
                let _ = response.send(session.pg_transaction_xid().map_err(session_protocol_error));
            }
            SessionRequest::PgSqlFunctionDdl {
                schema,
                name,
                command,
                response,
            } => {
                let _ = response.send(pg_sql_function_ddl(&session, schema, &name, command));
            }
            SessionRequest::PgSequence { command, response } => {
                let _ = response.send(
                    session
                        .pg_sequence(&command)
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgLocalTemporaryModels { response } => {
                let _ = response.send(session.pg_local_temporary_models());
            }
            SessionRequest::PgStandardTableVisible {
                column,
                owner_only,
                constraint_only,
                database,
                table,
                response,
            } => {
                let _ = response.send(
                    (if owner_only {
                        session.pg_standard_view_owner(&table)
                    } else if constraint_only {
                        session.pg_standard_constraint_visible(&database, &table)
                    } else if let Some(column) = column {
                        session.pg_standard_column_visible(&database, &table, &column)
                    } else {
                        session.pg_standard_table_visible(&database, &table)
                    })
                    .map_err(session_protocol_error),
                );
            }
            SessionRequest::SplitRegisteredSQL { sql, response } => {
                let _ = response.send(
                    session
                        .split_sql_with_pg_extensions(&sql)
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgRegisterExtension {
                schema,
                arguments,
                result,
                implementation,
                definition,
                response,
            } => {
                let _ = response.send(
                    session
                        .pg_register_extension_function(
                            &schema,
                            arguments,
                            result,
                            &implementation,
                            definition,
                        )
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgUnregisterExtension { oid, response } => {
                let _ = response.send(
                    session
                        .pg_unregister_extension_function(oid)
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgInitializeNamespaces { response } => {
                let _ = response.send(
                    session
                        .pg_initialize_namespace_versions()
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgNamespaceFacts { response } => {
                let _ = response.send(session.pg_namespace_facts().map_err(session_protocol_error));
            }
            SessionRequest::CatalogSchemaSnapshot { response } => {
                let _ = response.send(session.catalog_schema_snapshot());
            }
            SessionRequest::PgBindRelation {
                schema,
                name,
                create,
                response,
            } => {
                let _ = response.send(
                    session
                        .pg_bind_relation(schema.as_deref(), &name, create)
                        .map_err(session_protocol_error),
                );
            }
            SessionRequest::PgCopyInBegin {
                database,
                schema,
                table,
                columns,
                response,
            } => {
                let result = session
                    .pg_copy_in_begin(
                        database.as_deref(),
                        schema.as_deref(),
                        &table,
                        columns.as_deref(),
                    )
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgCopyInPushRows { rows, response } => {
                let result = session
                    .pg_copy_in_push_rows(&rows)
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgCopyInPushBinaryRows { rows, response } => {
                let result = session
                    .pg_copy_in_push_binary_rows(&rows)
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgCopyInFinish { response } => {
                session.BeginProtocolResponse();
                let result = session.pg_copy_in_finish().map_err(session_protocol_error);
                cancellation.Reset();
                let _ = response.send((result, session.protocol_state()));
            }
            SessionRequest::PgCopyInAbort { response } => {
                session.pg_copy_in_abort();
                cancellation.Reset();
                let _ = response.send(Ok(()));
            }
            SessionRequest::PgCopyOutBegin {
                database,
                schema,
                table,
                columns,
                response,
            } => {
                let result = session
                    .pg_copy_out_begin(
                        database.as_deref(),
                        schema.as_deref(),
                        &table,
                        columns.as_deref(),
                    )
                    .map(|target| {
                        let native_types = target
                            .fields
                            .iter()
                            .map(|field| {
                                let tp = &field.column.FieldType;
                                crate::conn::NativeType {
                                    code: tp.GetType(),
                                    flags: tp.GetFlag(),
                                    length: tp.GetFlen(),
                                    decimal: tp.GetDecimal(),
                                    postgresql_text_oid: tp.PostgreSQLTextOid(),
                                    postgresql_array_element: tp.PostgreSQLArrayElement(),
                                    postgresql_record_fields: tp
                                        .PostgreSQLRecordFields()
                                        .map(|fields| fields.to_vec()),
                                }
                            })
                            .collect();
                        let columns = target.fields.iter().map(protocol_result_column).collect();
                        PgCopyOutDescriptor {
                            columns,
                            native_types,
                        }
                    })
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgCopyOutNextBatch { max_rows, response } => {
                let result = session
                    .pg_copy_out_next_batch(max_rows)
                    .map(|rows| {
                        rows.into_iter()
                            .map(|row| {
                                row.into_iter()
                                    .map(|cell| match cell {
                                        astersql_session::runtime::PgCopyOutCell::Null => {
                                            Value::Null
                                        }
                                        astersql_session::runtime::PgCopyOutCell::Text(s) => {
                                            Value::Text(s)
                                        }
                                        astersql_session::runtime::PgCopyOutCell::Bytes(b) => {
                                            Value::Bytes(b)
                                        }
                                    })
                                    .collect()
                            })
                            .collect()
                    })
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgCopyOutClose { response } => {
                session.pg_copy_out_close();
                cancellation.Reset();
                let _ = response.send(Ok(()));
            }
            SessionRequest::PgSchemaPath {
                path,
                command,
                response,
            } => {
                session.pg_search_path(path);
                let result = command
                    .as_ref()
                    .map_or(Ok(()), |command| session.pg_schema_command(command))
                    .and_then(|_| session.pg_effective_path())
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgNumericLocale {
                monetary,
                setting,
                response,
            } => {
                let _ = response.send(Ok(session.pg_numeric_locale(monetary, setting)));
            }
            SessionRequest::PgLcTime { setting, response } => {
                let _ = response.send(Ok(session.pg_lc_time(setting)));
            }
            SessionRequest::PgIntervalStyle { setting, response } => {
                let _ = response.send(Ok(session.pg_interval_style(setting)));
            }
            SessionRequest::PgTimestampTzInput { text, response } => {
                let result = session
                    .pg_timestamptz_input(&text)
                    .map(|v| v.to_string())
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::PgDateContext { order, response } => {
                session.begin_pg_date_statement();
                let result = session
                    .pg_date_context(order)
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::BeginCommand { response } => {
                session.WithSessionVars(|vars| vars.ResetDurationParse());
                let _ = response.send(());
            }
            SessionRequest::RecordCommandDuration {
                command,
                in_multi_statements,
                duration,
                response,
            } => {
                session.WithSessionVars(|vars| {
                    let statement_type = crate::conn::command_sql_type(
                        command,
                        in_multi_statements,
                        &vars.StmtCtx.StmtType,
                    );
                    for database in astersql_session::GetDBNames(Some(vars)) {
                        astersql_metrics::server::RecordCommandDuration(
                            statement_type,
                            &database,
                            &vars.StmtCtx.ResourceGroupName,
                            duration.as_secs_f64(),
                        );
                    }
                });
                let _ = response.send(());
            }
            SessionRequest::ChargeLongData { bytes, response } => {
                let _ = response.send(session.ChargeBoundLongData(bytes));
            }
            SessionRequest::LongDataMemorySnapshot { response } => {
                let _ = response.send(session.BoundLongDataMemorySnapshot());
            }
            SessionRequest::MaxAllowedPacket { response } => {
                let max = session.WithSessionVars(|vars| {
                    vars.GetSystemVar("max_allowed_packet")
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(astersql_sessionctx_vardef::DefMaxAllowedPacket)
                });
                let _ = response.send(max);
            }
            SessionRequest::UserConnectionQuota { response } => {
                let _ = response.send(session.user_connection_quota().map_err(packet_error));
            }
            SessionRequest::UserIdentity { response } => {
                let _ = response.send(session.authenticated_user_string());
            }
            #[cfg(test)]
            SessionRequest::WriteDuration { response } => {
                let _ = response.send(session.LastWriteSQLRespDurationForTest());
            }
            #[cfg(test)]
            SessionRequest::SetResultFault {
                operation,
                at,
                delay,
                fail,
                response,
            } => {
                results.set_fault(operation, at, delay, fail);
                let _ = response.send(());
            }
            #[cfg(test)]
            SessionRequest::ResultEvents { response } => {
                let _ = response.send(results.events());
            }
            SessionRequest::ExecuteLocalInfile {
                sql,
                data,
                response,
            } => {
                session.BeginProtocolResponse();
                let execution = session
                    .execute_with_load_data_reader(&sql, std::io::Cursor::new(data))
                    .map(|_| {
                        vec![QueryResult {
                            state: map_protocol_state(session.protocol_state()),
                            ..Default::default()
                        }]
                    })
                    .map_err(|error| ConnError::Session(error.to_string()));
                cancellation.Reset();
                let _ = response.send(execution);
            }
            SessionRequest::ExecuteStreaming {
                statements,
                fallback_batch_warnings,
                response,
            } => {
                execution_generation = execution_generation.saturating_add(1);
                let fallback_warnings = fallback_batch_warnings.map(|include_batch| {
                    if include_batch {
                        mysql_batch_warnings.as_slice()
                    } else {
                        &[]
                    }
                });
                let tracker = pg_result_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let _ = response.send(execute_on_session(
                    &session,
                    &cancellation,
                    u16::from(collation),
                    execution_generation,
                    statements,
                    Some(&mut results),
                    fallback_warnings,
                    tracker.as_ref(),
                ));
            }
            SessionRequest::ExecutePreparedStreaming {
                statement_id,
                arguments,
                response,
            } => {
                execution_generation = execution_generation.saturating_add(1);
                session.WithSessionVars(|vars| vars.ResetDurationParse());
                let tracker = pg_result_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let _ = response.send(execute_prepared_on_session(
                    &session,
                    &cancellation,
                    u16::from(collation),
                    execution_generation,
                    statement_id,
                    &arguments,
                    Some(&mut results),
                    tracker.as_ref(),
                ));
            }
            SessionRequest::ResultOperation {
                id,
                operation,
                response,
            } => {
                let _ = response.send(results.operate(id, operation));
            }
            SessionRequest::BindPgScramIdentity { identity, response } => {
                let (username, peer_host, matched_host) = identity.into_parts();
                let result = session
                    .pg_bind_scram_identity(username, peer_host, matched_host)
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::SetAuthenticatedUser {
                username,
                login_host,
                authenticated_host,
                has_process_privilege,
                response,
            } => {
                session.SetAuthenticatedIdentity(
                    username,
                    login_host,
                    authenticated_host,
                    has_process_privilege,
                );
                let result = if has_process_privilege {
                    session
                        .pg_register_bootstrap_role()
                        .map_err(session_protocol_error)
                } else {
                    Ok(())
                };
                let _ = response.send(result);
            }
            SessionRequest::Execute {
                statements,
                response,
            } => {
                execution_generation = execution_generation.saturating_add(1);
                let tracker = pg_result_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let result = execute_on_session(
                    &session,
                    &cancellation,
                    u16::from(collation),
                    execution_generation,
                    statements,
                    None,
                    None,
                    tracker.as_ref(),
                );
                let _ = response.send((result, session.protocol_state()));
            }
            SessionRequest::FieldList {
                table,
                wildcard,
                response,
            } => {
                let _ = response.send(field_list_on_session(&session, &table, &wildcard));
            }
            SessionRequest::Prepare {
                sql,
                parameter_oids,
                response,
            } => {
                let result = session
                    .protocol_parameter_types(&sql, &parameter_oids)
                    .and_then(|parameter_cast_oids| {
                        session
                            .prepare_protocol_statement_with_parameter_types(
                                &sql,
                                &parameter_cast_oids,
                            )
                            .map(|metadata| (metadata, parameter_cast_oids))
                    })
                    .and_then(
                        |((statement_id, parameter_count, fields), parameter_cast_oids)| {
                            let execution_fields = if parameter_count == 0
                                && session.sql_dialect()
                                    == astersql_parser_ast::SqlDialect::PostgreSQL
                            {
                                session.describe_execution_result_fields(&sql)?
                            } else {
                                fields.clone()
                            };
                            Ok(PreparedMetadata {
                                execution_native_types: execution_fields
                                    .iter()
                                    .map(|field| {
                                        let tp = &field.column.FieldType;
                                        crate::conn::NativeType {
                                            code: tp.GetType(),
                                            flags: tp.GetFlag(),
                                            length: tp.GetFlen(),
                                            decimal: tp.GetDecimal(),
                                            postgresql_text_oid: tp.PostgreSQLTextOid(),
                                            postgresql_array_element: tp.PostgreSQLArrayElement(),
                                            postgresql_record_fields: tp
                                                .PostgreSQLRecordFields()
                                                .map(|fields| fields.to_vec()),
                                        }
                                    })
                                    .collect(),
                                catalog_column_origins: Vec::new(),
                                column_origins: fields
                                    .iter()
                                    .map(|field| field.column_origin)
                                    .collect(),
                                parameter_cast_oids,
                                native_types: fields
                                    .iter()
                                    .map(|field| {
                                        let tp = &field.column.FieldType;
                                        crate::conn::NativeType {
                                            code: tp.GetType(),
                                            flags: tp.GetFlag(),
                                            length: tp.GetFlen(),
                                            decimal: tp.GetDecimal(),
                                            postgresql_text_oid: tp.PostgreSQLTextOid(),
                                            postgresql_array_element: tp.PostgreSQLArrayElement(),
                                            postgresql_record_fields: tp
                                                .PostgreSQLRecordFields()
                                                .map(|fields| fields.to_vec()),
                                        }
                                    })
                                    .collect(),
                                statement_id: u32::try_from(statement_id).map_err(|_| {
                                    astersql_session::SessionError::new(
                                        "prepared statement id exceeds protocol width",
                                    )
                                })?,
                                parameter_count,
                                columns: fields.iter().map(protocol_result_column).collect(),
                            })
                        },
                    )
                    .map(|metadata| (metadata, session.protocol_state()))
                    .map_err(session_protocol_error);
                let _ = response.send(result);
            }
            SessionRequest::ExecutePrepared {
                statement_id,
                arguments,
                response,
            } => {
                execution_generation = execution_generation.saturating_add(1);
                session.WithSessionVars(|vars| vars.ResetDurationParse());
                let tracker = pg_result_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let result = execute_prepared_on_session(
                    &session,
                    &cancellation,
                    u16::from(collation),
                    execution_generation,
                    statement_id,
                    &arguments,
                    None,
                    tracker.as_ref(),
                );
                let _ = response.send(result);
            }
            SessionRequest::FinishProtocolResponse {
                write_duration,
                response,
            } => {
                session.FinishProtocolResponse(write_duration);
                let _ = response.send(());
            }
            SessionRequest::ClosePrepared {
                statement_id,
                response,
            } => {
                let result = session
                    .close_protocol_statement(u64::from(statement_id))
                    .map_err(|error| ConnError::Session(error.to_string()));
                let _ = response.send(result);
            }
            SessionRequest::Reset { response } => {
                let result = session
                    .reset_connection()
                    .map(|()| session.protocol_state())
                    .map_err(|error| ConnError::Session(error.to_string()));
                let _ = response.send(result);
            }
            SessionRequest::Shutdown => break,
        }
    }
}

fn render_default_value(value: &astersql_server_internal_column::DefaultValue) -> Option<Vec<u8>> {
    use astersql_server_internal_column::DefaultValue;

    match value {
        DefaultValue::Bool(value) => Some(if *value { b"1".to_vec() } else { b"0".to_vec() }),
        DefaultValue::Int(value) => Some(value.to_string().into_bytes()),
        DefaultValue::Uint(value) => Some(value.to_string().into_bytes()),
        DefaultValue::Float(value) => Some(value.to_string().into_bytes()),
        DefaultValue::String(value)
            if value == b"CURRENT_TIMESTAMP" || value == b"CURRENT_DATE" =>
        {
            None
        }
        DefaultValue::String(value) => Some(value.clone()),
    }
}

fn protocol_column(field: &astersql_planner_core_resolve::ResultField) -> ColumnInfo {
    let info = astersql_server_internal_column::ConvertColumnInfo(field);
    ColumnInfo {
        schema: info.Schema,
        table: info.Table,
        org_table: info.OrgTable,
        name: info.Name,
        org_name: info.OrgName,
        charset: info.Charset,
        column_length: info.ColumnLength,
        column_type: astersql_server_internal_column::dumpType(info.Type),
        flags: astersql_server_internal_column::DumpFlag(info.Type, info.Flag),
        decimals: info.Decimal,
        default_value: info.DefaultValue.as_ref().and_then(render_default_value),
    }
}

fn protocol_result_column(field: &ConcreteResultField) -> ColumnInfo {
    let resolved = astersql_planner_core_resolve::ResultField {
        column: Some(Rc::new(field.column.clone())),
        column_as_name: field.column_as_name.clone(),
        empty_org_name: false,
        table: None,
        table_as_name: field.table_as_name.clone(),
        db_name: field.db_name.clone(),
    };
    let mut column = protocol_column(&resolved);
    column.org_table = field.table_name.O.clone();
    column
}

fn field_list_on_session(
    session: &ConcreteSession,
    table: &str,
    _wildcard: &str,
) -> ConnResult<Vec<ColumnInfo>> {
    session
        .field_list(table)
        .map(|fields| fields.iter().map(protocol_column).collect())
        .map_err(|error| ConnError::Session(error.to_string()))
}

#[cfg(test)]
pub(crate) static DIALECT_EXECUTIONS: Mutex<Vec<(String, astersql_parser_ast::SqlDialect)>> =
    Mutex::new(Vec::new());

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedExecBarrierStage {
    /// Canonical `ConcreteSession` worker has entered execution for this
    /// statement, immediately before `session.execute` /
    /// `session.execute_protocol_statement` runs (and therefore before any
    /// autocommit DML or `COMMIT` can commit to storage).
    BeforeExecute,
    /// Canonical `ConcreteSession` execution has entered the statement and
    /// produced live `ConcreteRecordSet`(s), before rows are materialized and
    /// closed and before `SQLKiller` is reset.
    ActiveInExecution,
    /// Mid-materialization inside `result_from_record_set`: exactly `after_rows`
    /// rows have been pulled from the live `ConcreteRecordSet` and stored in
    /// the local source-row buffer while the scan handle remains open.
    DuringRowsMaterialization { after_rows: usize },
    /// Rows have been materialized and `ConcreteRecordSet`(s) closed, just
    /// before returning results from the session worker.
    AfterRowsMaterialized,
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct SharedExecBarrierEvent {
    pub(crate) connection_id: u64,
    pub(crate) backend_pid: Option<u32>,
    pub(crate) dialect: astersql_parser_ast::SqlDialect,
    pub(crate) generation: u64,
    pub(crate) stage: SharedExecBarrierStage,
    pub(crate) statement: String,
    pub(crate) materialized_rows: usize,
    pub(crate) materialized_source_bytes: usize,
}

#[cfg(test)]
struct SharedExecBarrierState {
    target_dialect: Option<astersql_parser_ast::SqlDialect>,
    target_backend_pid: Option<u32>,
    sql_contains: Option<String>,
    stage: SharedExecBarrierStage,
    wake_on_cancel: bool,
    entered: mpsc::SyncSender<SharedExecBarrierEvent>,
    release: mpsc::Receiver<()>,
}

#[cfg(test)]
static SHARED_EXEC_BARRIER: Mutex<Option<SharedExecBarrierState>> = Mutex::new(None);
#[cfg(test)]
static SHARED_EXEC_BARRIER_ARMED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub(crate) struct SharedExecBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for SharedExecBarrierGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = SHARED_EXEC_BARRIER.lock() {
            *slot = None;
            SHARED_EXEC_BARRIER_ARMED.store(false, Ordering::Release);
        }
    }
}

/// Install a deterministic one-shot barrier inside the canonical session
/// execution worker (`execute_on_session` / `execute_prepared_on_session`).
///
/// When a matching statement reaches `stage`, the worker reports the real
/// connection identity, execution generation, and redacted SQL on the returned
/// receiver, then pauses until `release` is signaled (or dropped) or, when
/// `wake_on_cancel` is true, until `SQLKiller` receives a real kill signal
/// (from `CancelRequest` or peer disconnect via `IsConnectionAlive`).
#[cfg(test)]
pub(crate) fn install_shared_exec_barrier(
    target_dialect: Option<astersql_parser_ast::SqlDialect>,
    target_backend_pid: Option<u32>,
    sql_contains: Option<&str>,
    stage: SharedExecBarrierStage,
    wake_on_cancel: bool,
) -> (
    SharedExecBarrierGuard,
    mpsc::Receiver<SharedExecBarrierEvent>,
    mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let mut slot = SHARED_EXEC_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(SharedExecBarrierState {
        target_dialect,
        target_backend_pid,
        sql_contains: sql_contains.map(str::to_ascii_lowercase),
        stage,
        wake_on_cancel,
        entered: entered_tx,
        release: release_rx,
    });
    SHARED_EXEC_BARRIER_ARMED.store(true, Ordering::Release);
    (
        SharedExecBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
fn maybe_pause_shared_exec_barrier(
    session: &ConcreteSession,
    cancellation: &SQLKiller,
    generation: u64,
    statement: &str,
    stage: SharedExecBarrierStage,
) {
    let _ = maybe_pause_shared_exec_barrier_with_progress(
        session,
        cancellation,
        generation,
        statement,
        stage,
        0,
        0,
    );
}

#[cfg(test)]
fn maybe_pause_shared_exec_barrier_with_progress(
    session: &ConcreteSession,
    cancellation: &SQLKiller,
    generation: u64,
    statement: &str,
    stage: SharedExecBarrierStage,
    materialized_rows: usize,
    materialized_source_bytes: usize,
) -> bool {
    if !SHARED_EXEC_BARRIER_ARMED.load(Ordering::Acquire) {
        return false;
    }
    let connection_id = session.connection_id();
    let dialect = session.sql_dialect();
    let backend_pid = astersql_expression::pg_backend_pid(connection_id).map(|pid| pid as u32);
    let pending = {
        let mut slot = SHARED_EXEC_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.stage == stage
                && state
                    .target_dialect
                    .is_none_or(|expected| expected == dialect)
                && state
                    .target_backend_pid
                    .is_none_or(|expected| backend_pid == Some(expected))
                && state
                    .sql_contains
                    .as_ref()
                    .is_none_or(|needle| statement.to_ascii_lowercase().contains(needle))
        });
        if matches {
            let taken = slot.take();
            SHARED_EXEC_BARRIER_ARMED.store(false, Ordering::Release);
            taken
        } else {
            None
        }
    };
    if let Some(state) = pending {
        let event = SharedExecBarrierEvent {
            connection_id,
            backend_pid,
            dialect,
            generation,
            stage,
            statement: astersql_privilege_privileges::pg_scram_sql_for_observation(statement)
                .to_owned(),
            materialized_rows,
            materialized_source_bytes,
        };
        let _ = state.entered.send(event);
        loop {
            if state.wake_on_cancel {
                cancellation.CheckConnectionAlive();
                if cancellation.GetKillSignal() != 0 {
                    break;
                }
            }
            match state.release.recv_timeout(Duration::from_millis(5)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
        return true;
    }
    false
}

struct ResetKillerGuard<'a>(&'a SQLKiller);

impl Drop for ResetKillerGuard<'_> {
    fn drop(&mut self) {
        self.0.Reset();
    }
}

fn pg_sql_function_ddl(
    session: &ConcreteSession,
    schema: Option<String>,
    name: &str,
    command: PgSqlFunctionCommand,
) -> ConnResult<()> {
    use astersql_session::runtime::{
        PgFunctionError, pg_extension_declarations, pg_sql_function_definitions,
    };

    let diagnostic = |state, message: &str| {
        ConnError::PgFunction(PgFunctionError {
            state,
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
        })
    };
    let schema = match (schema, &command) {
        (Some(schema), _) => schema,
        (None, PgSqlFunctionCommand::Create(_)) => session
            .pg_effective_path()
            .map_err(session_protocol_error)?
            .into_iter()
            .next()
            .ok_or_else(|| diagnostic("3F000", "no schema has been selected to create in"))?,
        (None, PgSqlFunctionCommand::Drop { argument_type }) => {
            let mut path = session
                .pg_effective_path()
                .map_err(session_protocol_error)?;
            // Match the function binder's implicit catalog and temporary schema rules.
            if !path.iter().any(|schema| schema == "pg_catalog") {
                path.insert(0, "pg_catalog".into());
            }
            let namespaces = session
                .pg_namespace_facts()
                .map_err(session_protocol_error)?;
            let extensions = pg_extension_declarations(&namespaces);
            let arguments = [*argument_type];
            let (schema, extension) = path
                .iter()
                .filter(|schema| !schema.starts_with("pg_temp_"))
                .find_map(|schema| {
                    let ns = namespaces
                        .iter()
                        .find(|ns| &ns.name == schema && ns.usage)?;
                    let exists = pg_sql_function_definitions(&namespaces).any(|definition| {
                        definition.namespace == ns.id
                            && definition.name == name
                            && definition.spec.argument_type == *argument_type
                    });
                    let extension = extensions.iter().any(|definition| {
                        definition.namespace == ns.id
                            && definition.name == name
                            && definition.arguments == arguments
                    });
                    (exists || extension).then_some((schema, extension))
                })
                .ok_or_else(|| diagnostic("42883", "function does not exist"))?;
            if extension {
                return Err(diagnostic(
                    "0A000",
                    "DROP FUNCTION only supports stored SQL functions",
                ));
            }
            schema.clone()
        }
    };
    match command {
        PgSqlFunctionCommand::Create(spec) => session.pg_create_sql_function(&schema, name, spec),
        PgSqlFunctionCommand::Drop { argument_type } => {
            session.pg_drop_sql_function(&schema, name, &[argument_type])
        }
    }
    .map(|_| ())
    .map_err(session_protocol_error)
}

pub(crate) fn session_protocol_error(error: astersql_session::SessionError) -> ConnError {
    let shared = error.clone().into_shared();
    if astersql_store_driver_error::ErrTiFlashServerTimeout.Equal(Some(&shared)) {
        return ConnError::TiFlashServerTimeout(
            astersql_store_driver_error::ErrTiFlashServerTimeout.GetMsg(),
        );
    }
    if let Some(cause) = astersql_parser_terror::errors::Cause(Some(&shared))
        && let Some(normalized) = cause.downcast_ref::<astersql_parser_terror::errors::Error>()
        && matches!(normalized.Code(), 3140 | 3143)
    {
        return ConnError::Session(normalized.to_string());
    }

    if let Some(function) = error.pg_function_error() {
        return ConnError::PgFunction(function);
    }
    if let Some(text) = error.pg_text_error() {
        return ConnError::PgText(text);
    }
    if let Some(float8) = error.pg_float8_error() {
        return ConnError::PgFloat8(float8);
    }
    if let Some(float4) = error.pg_float4_error() {
        return ConnError::PgFloat4(float4);
    }
    if let Some(json) = error.pg_json_error() {
        return ConnError::PgJson(json);
    }
    if let Some(uuid) = error.pg_uuid_error() {
        return ConnError::PgUuid(uuid);
    }
    if let Some(temporal) = error.pg_temporal_error() {
        return ConnError::PgTemporal(temporal);
    }
    if let Some(numeric) = error.pg_numeric_error() {
        return ConnError::PgNumeric(numeric);
    }
    if let Some(boolean) = error.pg_bool_error() {
        return ConnError::PgBool(boolean);
    }
    if let Some(array) = error.pg_array_error() {
        return ConnError::PgArray(array);
    }
    match error.pg_int4_error() {
        Some(error) => ConnError::PgInt4(error),
        None => ConnError::Session(error.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_on_session(
    session: &ConcreteSession,
    cancellation: &SQLKiller,
    collation: u16,
    execution_generation: u64,
    statements: Vec<String>,
    mut streaming: Option<&mut super::protocol_result::WorkerResults>,
    fallback_warnings: Option<&[(u16, String)]>,
    pg_tracker: Option<&Arc<crate::pg_result::PgResultMaterializationTracker>>,
) -> ConnResult<Vec<QueryResult>> {
    let _ = execution_generation;
    let mut results = Vec::with_capacity(statements.len());
    for statement in statements {
        let _reset_killer = ResetKillerGuard(cancellation);
        #[cfg(test)]
        maybe_pause_shared_exec_barrier(
            session,
            cancellation,
            execution_generation,
            &statement,
            SharedExecBarrierStage::BeforeExecute,
        );
        if let Err(killed) = cancellation.HandleSignal() {
            return Err(ConnError::Session(killed.to_string()));
        }
        #[cfg(test)]
        if statement.contains("pg_core_pg_identity") || statement.contains("pg_core_mysql_identity")
        {
            DIALECT_EXECUTIONS
                .lock()
                .unwrap()
                .push((statement.clone(), session.sql_dialect()));
        }
        session.BeginProtocolResponse();
        let execution = match fallback_warnings {
            Some(warnings) => session.execute_mysql_text_fallback(&statement, warnings),
            None => session.execute(&statement),
        }
        .map_err(session_protocol_error);
        let record_sets = execution?;
        #[cfg(test)]
        if let Some(streaming) = streaming.as_deref()
            && let Err(error) = streaming.check_retry_execution(|| {
                session.WithSessionVars(|vars| {
                    vars.GetIsolationReadEngines()
                        .contains(&astersql_kv::StoreType::TiFlash)
                })
            })
        {
            drop(record_sets);
            session.FinishProtocolResponse(Duration::ZERO);
            return Err(error);
        }
        #[cfg(test)]
        maybe_pause_shared_exec_barrier(
            session,
            cancellation,
            execution_generation,
            &statement,
            SharedExecBarrierStage::ActiveInExecution,
        );
        if let Err(killed) = cancellation.HandleSignal() {
            for mut record_set in record_sets {
                let _ = record_set.close();
            }
            session.FinishProtocolResponse(Duration::ZERO);
            return Err(ConnError::Session(killed.to_string()));
        }
        let state = map_protocol_state(session.protocol_state());
        if record_sets.is_empty() {
            results.push(QueryResult {
                state,
                ..QueryResult::default()
            });
        } else {
            let mut record_sets_iter = record_sets.into_iter();
            while let Some(record_set) = record_sets_iter.next() {
                let materialized = if let Some(streaming) = streaming.as_deref_mut() {
                    let (initial, maximum) = protocol_chunk_sizes(session);
                    streaming.register(record_set, state.clone(), collation, initial, maximum)
                } else {
                    result_from_record_set(
                        record_set,
                        state.clone(),
                        collation,
                        cancellation,
                        pg_tracker,
                        session,
                        execution_generation,
                        &statement,
                    )
                };
                let mut result = match materialized {
                    Ok(result) => result,
                    Err(error) => {
                        for mut remaining in record_sets_iter {
                            let _ = remaining.close();
                        }
                        session.FinishProtocolResponse(Duration::ZERO);
                        return Err(error);
                    }
                };
                // Preserve engine metadata separately from existing MySQL wire columns.
                // Metadata unavailable from the native resolver remains explicit.
                if !result.columns.is_empty()
                    && let Ok(fields) = session.describe_execution_result_fields(&statement)
                {
                    // PG result labels come from the same original-AST resolver
                    // as Describe, including constant constructors and literals.
                    // Keep the existing MySQL result-column contract unchanged.
                    if session.sql_dialect() == astersql_parser_ast::SqlDialect::PostgreSQL
                        && result.columns.len() == fields.len()
                    {
                        for (column, field) in result.columns.iter_mut().zip(&fields) {
                            column.name = field.column_as_name.O.clone();
                        }
                    }
                    result.column_origins =
                        fields.iter().map(|field| field.column_origin).collect();
                    result.native_types = fields
                        .iter()
                        .map(|field| {
                            let tp = &field.column.FieldType;
                            crate::conn::NativeType {
                                code: tp.GetType(),
                                flags: tp.GetFlag(),
                                length: tp.GetFlen(),
                                decimal: tp.GetDecimal(),
                                postgresql_text_oid: tp.PostgreSQLTextOid(),
                                postgresql_array_element: tp.PostgreSQLArrayElement(),
                                postgresql_record_fields: tp
                                    .PostgreSQLRecordFields()
                                    .map(|fields| fields.to_vec()),
                            }
                        })
                        .collect();
                }
                results.push(result);
            }
        }
        #[cfg(test)]
        maybe_pause_shared_exec_barrier(
            session,
            cancellation,
            execution_generation,
            &statement,
            SharedExecBarrierStage::AfterRowsMaterialized,
        );
    }
    Ok(results)
}

fn prepared_argument(
    parameter: &crate::conn_stmt::BinaryParam,
) -> ConnResult<ConcretePreparedArgument> {
    if parameter.is_null || parameter.tp == 0x06 {
        return Ok(ConcretePreparedArgument::Null);
    }
    let fixed = |length: usize| {
        parameter
            .value
            .get(..length)
            .ok_or(ConnError::MalformedPacket("prepared parameter value"))
    };
    Ok(match parameter.tp {
        crate::pg_extended::PG_FLOAT4_PARAMETER => {
            ConcretePreparedArgument::Float4Bits(u32::from_le_bytes(fixed(4)?.try_into().unwrap()))
        }
        crate::pg_extended::PG_FLOAT4_ARRAY_PARAMETER => {
            ConcretePreparedArgument::Float4Array(parameter.value.clone())
        }
        crate::pg_extended::PG_FLOAT8_PARAMETER => {
            ConcretePreparedArgument::Float8Bits(u64::from_le_bytes(fixed(8)?.try_into().unwrap()))
        }
        crate::pg_extended::PG_FLOAT8_ARRAY_PARAMETER => {
            ConcretePreparedArgument::Float8Array(parameter.value.clone())
        }
        0x01 => {
            let value = fixed(1)?[0];
            if parameter.unsigned {
                ConcretePreparedArgument::Unsigned(u64::from(value))
            } else {
                ConcretePreparedArgument::Signed(i64::from(value as i8))
            }
        }
        0x02 | 0x0d => {
            let bytes: [u8; 2] = fixed(2)?.try_into().expect("two-byte parameter");
            if parameter.unsigned {
                ConcretePreparedArgument::Unsigned(u64::from(u16::from_le_bytes(bytes)))
            } else {
                ConcretePreparedArgument::Signed(i64::from(i16::from_le_bytes(bytes)))
            }
        }
        0x03 | 0x09 => {
            let bytes: [u8; 4] = fixed(4)?.try_into().expect("four-byte parameter");
            if parameter.unsigned {
                ConcretePreparedArgument::Unsigned(u64::from(u32::from_le_bytes(bytes)))
            } else {
                ConcretePreparedArgument::Signed(i64::from(i32::from_le_bytes(bytes)))
            }
        }
        0x08 => {
            let bytes: [u8; 8] = fixed(8)?.try_into().expect("eight-byte parameter");
            if parameter.unsigned {
                ConcretePreparedArgument::Unsigned(u64::from_le_bytes(bytes))
            } else {
                ConcretePreparedArgument::Signed(i64::from_le_bytes(bytes))
            }
        }
        0x04 => {
            let bytes: [u8; 4] = fixed(4)?.try_into().expect("float parameter");
            ConcretePreparedArgument::Float(f64::from(f32::from_le_bytes(bytes)))
        }
        0x05 => {
            let bytes: [u8; 8] = fixed(8)?.try_into().expect("double parameter");
            ConcretePreparedArgument::Float(f64::from_le_bytes(bytes))
        }
        0xf6 => ConcretePreparedArgument::Decimal(
            String::from_utf8(parameter.value.clone())
                .map_err(|_| ConnError::MalformedPacket("DECIMAL parameter is not UTF-8"))?,
        ),
        0x0f | 0xfd | 0xfe => ConcretePreparedArgument::Text(
            String::from_utf8(parameter.value.clone())
                .map_err(|_| ConnError::MalformedPacket("text parameter is not UTF-8"))?,
        ),
        0x07 | 0x0a | 0x0b | 0x0c => ConcretePreparedArgument::Temporal(decode_binary_temporal(
            parameter.tp,
            &parameter.value,
        )?),
        0x00 | 0x10 | 0xf7..=0xfc | 0xff => {
            ConcretePreparedArgument::Bytes(parameter.value.clone())
        }
        tp => {
            return Err(ConnError::Session(format!(
                "prepared parameter type {tp} is not supported"
            )));
        }
    })
}

fn decode_binary_temporal(tp: u8, value: &[u8]) -> ConnResult<String> {
    if tp == 0x0b {
        if value.is_empty() {
            return Ok("00:00:00".to_owned());
        }
        if !matches!(value.len(), 8 | 12) {
            return Err(ConnError::MalformedPacket("TIME parameter length"));
        }
        let negative = value[0] != 0;
        let days = u32::from_le_bytes(value[1..5].try_into().expect("TIME days"));
        let hours = days * 24 + u32::from(value[5]);
        let mut rendered = format!(
            "{}{hours:02}:{:02}:{:02}",
            if negative { "-" } else { "" },
            value[6],
            value[7]
        );
        if value.len() == 12 {
            let micros = u32::from_le_bytes(value[8..12].try_into().expect("TIME micros"));
            rendered.push_str(&format!(".{micros:06}"));
        }
        return Ok(rendered);
    }
    if value.is_empty() {
        return Ok("0000-00-00".to_owned());
    }
    if !matches!(value.len(), 4 | 7 | 11) {
        return Err(ConnError::MalformedPacket("date/time parameter length"));
    }
    let year = u16::from_le_bytes(value[0..2].try_into().expect("date year"));
    let date = format!("{year:04}-{:02}-{:02}", value[2], value[3]);
    if tp == 0x0a || value.len() == 4 {
        return Ok(date);
    }
    let mut rendered = format!("{date} {:02}:{:02}:{:02}", value[4], value[5], value[6]);
    if value.len() == 11 {
        let micros = u32::from_le_bytes(value[7..11].try_into().expect("datetime micros"));
        rendered.push_str(&format!(".{micros:06}"));
    }
    Ok(rendered)
}

#[allow(clippy::too_many_arguments)]
fn execute_prepared_on_session(
    session: &ConcreteSession,
    cancellation: &SQLKiller,
    collation: u16,
    execution_generation: u64,
    statement_id: u32,
    arguments: &[crate::conn_stmt::BinaryParam],
    streaming: Option<&mut super::protocol_result::WorkerResults>,
    pg_tracker: Option<&Arc<crate::pg_result::PgResultMaterializationTracker>>,
) -> ConnResult<QueryResult> {
    let _ = execution_generation;
    let _reset_killer = ResetKillerGuard(cancellation);
    #[cfg(test)]
    let prepared_tag = format!("prepared:{statement_id}");
    #[cfg(not(test))]
    let prepared_tag = "";
    #[cfg(test)]
    maybe_pause_shared_exec_barrier(
        session,
        cancellation,
        execution_generation,
        &prepared_tag,
        SharedExecBarrierStage::BeforeExecute,
    );
    if let Err(killed) = cancellation.HandleSignal() {
        return Err(ConnError::Session(killed.to_string()));
    }
    let arguments = arguments
        .iter()
        .map(prepared_argument)
        .collect::<ConnResult<Vec<_>>>()?;
    session.BeginProtocolResponse();
    let execution = session
        .execute_protocol_statement(u64::from(statement_id), &arguments)
        .map_err(session_protocol_error);
    let mut record_sets = execution?;
    #[cfg(test)]
    if let Some(streaming) = streaming.as_deref()
        && let Err(error) = streaming.check_retry_execution(|| {
            session.WithSessionVars(|vars| {
                vars.GetIsolationReadEngines()
                    .contains(&astersql_kv::StoreType::TiFlash)
            })
        })
    {
        drop(record_sets);
        session.FinishProtocolResponse(Duration::ZERO);
        return Err(error);
    }
    #[cfg(test)]
    maybe_pause_shared_exec_barrier(
        session,
        cancellation,
        execution_generation,
        &prepared_tag,
        SharedExecBarrierStage::ActiveInExecution,
    );
    if let Err(killed) = cancellation.HandleSignal() {
        for mut record_set in record_sets {
            let _ = record_set.close();
        }
        session.FinishProtocolResponse(Duration::ZERO);
        return Err(ConnError::Session(killed.to_string()));
    }
    if record_sets.len() > 1 {
        return Err(ConnError::Session(
            "prepared SQL returned multiple result sets".to_owned(),
        ));
    }
    let state = map_protocol_state(session.protocol_state());
    let result = match record_sets.pop() {
        Some(record_set) => match streaming {
            Some(streaming)
                if session.sql_dialect() != astersql_parser_ast::SqlDialect::PostgreSQL
                    || record_set.has_live_srf() =>
            {
                // A PG SRF must not evaluate a future outer row merely to fill
                // a transport chunk beyond this Execute's demand.
                let (initial, maximum) = if record_set.has_live_srf() {
                    (1, 1)
                } else {
                    protocol_chunk_sizes(session)
                };
                streaming.register(record_set, state, collation, initial, maximum)
            }
            _ => result_from_record_set(
                record_set,
                state,
                collation,
                cancellation,
                pg_tracker,
                session,
                execution_generation,
                &prepared_tag,
            ),
        },
        None => Ok(QueryResult {
            state,
            ..QueryResult::default()
        }),
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            session.FinishProtocolResponse(Duration::ZERO);
            return Err(error);
        }
    };
    #[cfg(test)]
    maybe_pause_shared_exec_barrier(
        session,
        cancellation,
        execution_generation,
        &prepared_tag,
        SharedExecBarrierStage::AfterRowsMaterialized,
    );
    Ok(result)
}

fn map_protocol_state(state: ConcreteProtocolState) -> SessionState {
    SessionState {
        affected_rows: state.affected_rows,
        last_insert_id: state.last_insert_id,
        warning_count: state.warning_count,
        status: state.status,
        resource_group: "default".to_owned(),
        ..SessionState::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn result_from_record_set(
    mut record_set: astersql_session::runtime::ConcreteRecordSet,
    state: SessionState,
    collation: u16,
    cancellation: &SQLKiller,
    pg_tracker: Option<&Arc<crate::pg_result::PgResultMaterializationTracker>>,
    session: &ConcreteSession,
    execution_generation: u64,
    statement: &str,
) -> ConnResult<QueryResult> {
    let _ = (session, execution_generation, statement);
    let mut scan_guard = pg_tracker.map(|tracker| tracker.begin_materializing_scan());
    if let Err(killed) = cancellation.HandleSignal() {
        if let Some(guard) = scan_guard.as_mut() {
            guard.mark_interrupted();
        }
        let _ = record_set.close();
        return Err(ConnError::Session(killed.to_string()));
    }
    let mut result = result_metadata(&record_set, state, collation);
    let mut rows = Vec::new();
    let mut source_guard = pg_tracker.map(|tracker| tracker.track_source_rows(0));
    while let Some(row) = match record_set.next_row().map_err(session_protocol_error) {
        Ok(next) => next,
        Err(error) => {
            if let Some(guard) = scan_guard.as_mut() {
                guard.mark_interrupted();
            }
            let _ = record_set.close();
            return Err(error);
        }
    } {
        if let Err(killed) = cancellation.HandleSignal() {
            if let Some(guard) = scan_guard.as_mut() {
                guard.mark_interrupted();
            }
            let _ = record_set.close();
            return Err(ConnError::Session(killed.to_string()));
        }
        let converted: Vec<Value> = row.into_iter().map(protocol_value).collect();
        if let Some(guard) = source_guard.as_mut() {
            let row_bytes = std::mem::size_of::<Vec<Value>>().saturating_add(
                converted
                    .iter()
                    .map(crate::pg_result::value_memory_bytes)
                    .fold(0usize, usize::saturating_add),
            );
            guard.add_bytes(row_bytes);
        }
        rows.push(converted);
        #[cfg(test)]
        {
            let materialized_bytes = source_guard.as_ref().map_or(0, |guard| guard.bytes());
            if maybe_pause_shared_exec_barrier_with_progress(
                session,
                cancellation,
                execution_generation,
                statement,
                SharedExecBarrierStage::DuringRowsMaterialization {
                    after_rows: rows.len(),
                },
                rows.len(),
                materialized_bytes,
            ) {
                cancellation.CheckConnectionAlive();
                if let Err(killed) = cancellation.HandleSignal() {
                    if let Some(guard) = scan_guard.as_mut() {
                        guard.mark_interrupted();
                    }
                    let _ = record_set.close();
                    return Err(ConnError::Session(killed.to_string()));
                }
            }
        }
    }
    record_set.close().map_err(session_protocol_error)?;
    drop(scan_guard);
    drop(source_guard);
    result.rows = rows;
    Ok(result)
}

fn protocol_chunk_sizes(session: &ConcreteSession) -> (usize, usize) {
    session.WithSessionVars(|vars| {
        let initial = vars
            .GetSystemVar("tidb_init_chunk_size")
            .and_then(|value| value.parse().ok())
            .unwrap_or(32);
        let maximum = vars
            .GetSystemVar("tidb_max_chunk_size")
            .and_then(|value| value.parse().ok())
            .unwrap_or(1024);
        (initial, maximum)
    })
}

pub(crate) fn result_metadata(
    record_set: &astersql_session::runtime::ConcreteRecordSet,
    state: SessionState,
    collation: u16,
) -> QueryResult {
    let native_types = record_set
        .result_fields()
        .iter()
        .map(|field| {
            field.as_ref().map(|field| {
                let tp = &field.column.FieldType;
                crate::conn::NativeType {
                    code: tp.GetType(),
                    flags: tp.GetFlag(),
                    length: tp.GetFlen(),
                    decimal: tp.GetDecimal(),
                    postgresql_text_oid: tp.PostgreSQLTextOid(),
                    postgresql_array_element: tp.PostgreSQLArrayElement(),
                    postgresql_record_fields: tp
                        .PostgreSQLRecordFields()
                        .map(|fields| fields.to_vec()),
                }
            })
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    let columns = record_set
        .columns()
        .iter()
        .zip(record_set.result_fields())
        .map(|(name, field)| {
            field
                .as_ref()
                .map(protocol_result_column)
                .unwrap_or_else(|| ColumnInfo {
                    schema: String::new(),
                    table: String::new(),
                    org_table: String::new(),
                    name: name.clone(),
                    org_name: String::new(),
                    charset: collation,
                    column_length: DEFAULT_COLUMN_LENGTH,
                    column_type: MYSQL_TYPE_VAR_STRING,
                    flags: 0,
                    decimals: 0,
                    default_value: None,
                })
        })
        .collect();
    QueryResult {
        native_types,
        column_origins: record_set
            .result_fields()
            .iter()
            .map(|field| field.as_ref().and_then(|field| field.column_origin))
            .collect(),
        columns,
        state,
        ..QueryResult::default()
    }
}

pub(crate) fn protocol_value(value: String) -> Value {
    const PREFIX: &str = "__astersql_binary_hex__:";
    // Canonical record sets use the internal sentinel for newer
    // paths, while legacy relational rows still render SQL NULL
    // as `<nil>`. Normalize both at the protocol boundary so the
    // text and binary encoders emit MySQL NULL, never literal text.
    if value == CONCRETE_NULL_VALUE || value == "<nil>" {
        return Value::Null;
    }
    let Some(hex) = value.strip_prefix(PREFIX) else {
        return Value::Text(value);
    };
    if hex.len() % 2 != 0 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Value::Text(value);
    }
    let bytes = hex
        .as_bytes()
        .chunks(2)
        .map(|chunk| {
            let high = (chunk[0] as char).to_digit(16).unwrap_or_default();
            let low = (chunk[1] as char).to_digit(16).unwrap_or_default();
            ((high << 4) | low) as u8
        })
        .collect();
    Value::Bytes(bytes)
}

impl ConcreteTiDBContext {
    fn execute_streaming_statements(
        &self,
        statements: Vec<String>,
        fallback_batch_warnings: Option<bool>,
    ) -> ConnResult<Vec<QueryResult>> {
        if let Some(statement) = statements.last() {
            *self
                .last_statement
                .lock()
                .map_err(|_| ConnError::Poisoned("last statement"))? =
                astersql_privilege_privileges::pg_scram_sql_for_observation(statement).to_owned();
        }
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ExecuteStreaming {
            statements,
            fallback_batch_warnings,
            response: response_tx,
        })?;
        let mut results = response_rx.recv().map_err(packet_error)??;
        for result in &mut results {
            result.response_lifecycle = Some(self.response_lifecycle()?);
        }
        if let Some(result) = results.last() {
            *self
                .state
                .lock()
                .map_err(|_| ConnError::Poisoned("session state"))? = result.state.clone();
        }
        Ok(results)
    }

    fn split_registered_sql(&self, sql: &str) -> ConnResult<Vec<String>> {
        match SplitSQLStatementsWithDialect(sql, self.dialect) {
            Ok(statements) => Ok(statements),
            Err(error)
                if self.dialect == astersql_parser_ast::SqlDialect::PostgreSQL
                    && error
                        .pg_function_error()
                        .is_some_and(|e| e.state == "42883")
                    || self.dialect == astersql_parser_ast::SqlDialect::PostgreSQL
                        && error.pg_array_error().is_some_and(|e| e.state == "42883") =>
            {
                let (tx, rx) = mpsc::sync_channel(1);
                self.send_request(SessionRequest::SplitRegisteredSQL {
                    sql: sql.into(),
                    response: tx,
                })?;
                rx.recv().map_err(packet_error)?
            }
            Err(error) => {
                let diagnostic = astersql_privilege_privileges::pg_scram_sql_for_observation(sql);
                if diagnostic != sql {
                    return Err(ConnError::Session(
                        "invalid SCRAM credential statement".into(),
                    ));
                }
                Err(session_protocol_error(error))
            }
        }
    }

    fn send_request(&self, request: SessionRequest) -> ConnResult<()> {
        self.requests
            .lock()
            .map_err(|_| ConnError::Poisoned("session requests"))?
            .as_ref()
            .ok_or_else(|| ConnError::Session("session is closed".to_owned()))?
            .send(request)
            .map_err(packet_error)
    }

    fn ensure_not_cancelled(&self, cancel: &CancellationToken) -> ConnResult<()> {
        if cancel.is_cancelled() || self.cancel_requested.swap(false, Ordering::AcqRel) {
            self.cancellation.Reset();
            return Err(ConnError::Session(
                "query execution was interrupted".to_owned(),
            ));
        }
        Ok(())
    }

    fn response_lifecycle(&self) -> ConnResult<Arc<ResponseLifecycle>> {
        let sender = self
            .requests
            .lock()
            .map_err(|_| ConnError::Poisoned("session requests"))?
            .as_ref()
            .cloned()
            .ok_or_else(|| ConnError::Session("session is closed".to_owned()))?;
        Ok(ResponseLifecycle::new(move |write_duration| {
            let (response_tx, response_rx) = mpsc::sync_channel(1);
            if sender
                .send(SessionRequest::FinishProtocolResponse {
                    write_duration,
                    response: response_tx,
                })
                .is_ok()
            {
                let _ = response_rx.recv();
            }
        }))
    }
}

impl TiDBContext for ConcreteTiDBContext {
    fn pg_analyzed_index_entry_counts(
        &self,
        table_id: i64,
    ) -> std::collections::BTreeMap<i64, u64> {
        self.domain.analyzed_index_entry_counts(table_id)
    }

    fn pg_numeric_locale(
        &self,
        monetary: bool,
        setting: Option<(String, bool)>,
    ) -> ConnResult<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgNumericLocale {
            monetary,
            setting,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_lc_time(&self, setting: Option<(String, bool)>) -> ConnResult<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgLcTime {
            setting,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_interval_style(
        &self,
        setting: Option<astersql_types::pg_temporal::PgIntervalSetting>,
    ) -> ConnResult<astersql_types::pg_temporal::PgIntervalStyle> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgIntervalStyle {
            setting,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_timestamptz_input(&self, text: &str) -> ConnResult<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgTimestampTzInput {
            text: text.to_owned(),
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_date_context(
        &self,
        order: Option<astersql_types::pg_temporal::PgDateOrder>,
    ) -> ConnResult<astersql_types::pg_temporal::PgDateContext> {
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgDateContext {
            order,
            response: response_tx,
        })?;
        response_rx.recv().map_err(packet_error)?
    }
    fn begin_command(&self) {
        self.in_multi_statements.store(false, Ordering::Release);
        let (tx, rx) = mpsc::sync_channel(1);
        if self
            .send_request(SessionRequest::BeginCommand { response: tx })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    fn record_command_duration(&self, command: Command, duration: Duration) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self
            .send_request(SessionRequest::RecordCommandDuration {
                command,
                in_multi_statements: self.in_multi_statements.load(Ordering::Acquire),
                duration,
                response: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    fn charge_long_data(&self, bytes: i64) -> ConnResult<(bool, u64)> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ChargeLongData {
            bytes,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)
    }
    fn long_data_memory_snapshot(&self) -> ConnResult<(i64, i64)> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::LongDataMemorySnapshot { response: tx })?;
        rx.recv().map_err(packet_error)
    }
    fn max_allowed_packet(&self) -> ConnResult<u64> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::MaxAllowedPacket { response: tx })?;
        rx.recv().map_err(packet_error)
    }
    fn pg_session_identity(&self) -> ConnResult<(String, String)> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgSessionIdentity { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_set_role(&self, role: Option<String>) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgSetRole { role, response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_role_administrator(&self) -> ConnResult<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgRoleAdministrator { response: tx })?;
        rx.recv().map_err(packet_error)
    }
    fn pg_role_facts(&self) -> ConnResult<Vec<astersql_session::runtime::PgRoleFact>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgRoleFacts { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_role_command(&self, command: astersql_session::runtime::PgRoleCommand) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgRoleCommand {
            command,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_schema_privileges(
        &self,
        command: astersql_session::runtime::PgSchemaCommand,
    ) -> ConnResult<Option<(&'static str, String)>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgSchemaPrivileges {
            command,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_database_facts(
        &self,
        command: Option<astersql_session::runtime::PgDatabaseCommand>,
    ) -> ConnResult<Vec<astersql_session::runtime::PgDatabaseFact>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgDatabaseFacts {
            command,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_local_temporary_models(&self) -> ConnResult<Vec<astersql_meta_model::TableInfo>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgLocalTemporaryModels { response: tx })?;
        rx.recv().map_err(packet_error)
    }
    fn pg_standard_table_visible(
        &self,
        database: String,
        table: Arc<astersql_meta_model::TableInfo>,
    ) -> ConnResult<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgStandardTableVisible {
            column: None,
            owner_only: false,
            constraint_only: false,
            database,
            table,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_standard_constraint_visible(
        &self,
        database: String,
        table: Arc<astersql_meta_model::TableInfo>,
    ) -> ConnResult<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgStandardTableVisible {
            column: None,
            owner_only: false,
            constraint_only: true,
            database,
            table,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_standard_column_visible(
        &self,
        database: String,
        table: Arc<astersql_meta_model::TableInfo>,
        column: String,
    ) -> ConnResult<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgStandardTableVisible {
            column: Some(column),
            owner_only: false,
            constraint_only: false,
            database,
            table,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_standard_view_owner(
        &self,
        table: Arc<astersql_meta_model::TableInfo>,
    ) -> ConnResult<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgStandardTableVisible {
            column: None,
            owner_only: true,
            constraint_only: false,
            database: String::new(),
            table,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_register_extension_function(
        &self,
        schema: String,
        arguments: Vec<u32>,
        result: u32,
        implementation: String,
        definition: Arc<astersql_extension::FunctionDef>,
    ) -> ConnResult<i64> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgRegisterExtension {
            schema,
            arguments,
            result,
            implementation,
            definition,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_unregister_extension_function(&self, oid: i64) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgUnregisterExtension { oid, response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_namespace_facts(
        &self,
    ) -> Option<ConnResult<Vec<astersql_session::runtime::PgNamespaceFact>>> {
        let (tx, rx) = mpsc::sync_channel(1);
        Some(
            self.send_request(SessionRequest::PgNamespaceFacts { response: tx })
                .and_then(|_| rx.recv().map_err(packet_error)?),
        )
    }
    fn pg_bind_relation(
        &self,
        schema: Option<String>,
        name: String,
        create: bool,
    ) -> Option<ConnResult<String>> {
        let (tx, rx) = mpsc::sync_channel(1);
        Some(
            self.send_request(SessionRequest::PgBindRelation {
                schema,
                name,
                create,
                response: tx,
            })
            .and_then(|_| rx.recv().map_err(packet_error)?),
        )
    }
    fn pg_copy_in_begin(
        &self,
        database: Option<String>,
        schema: Option<String>,
        table: String,
        columns: Option<Vec<(String, bool)>>,
    ) -> ConnResult<astersql_session::runtime::PgCopyInTarget> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyInBegin {
            database,
            schema,
            table,
            columns,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_copy_in_push_rows(&self, rows: Vec<Vec<Option<String>>>) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyInPushRows {
            rows,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_copy_in_push_binary_rows(&self, rows: Vec<Vec<Option<Vec<u8>>>>) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyInPushBinaryRows {
            rows,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_copy_in_finish(&self) -> ConnResult<u64> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyInFinish { response: tx })?;
        let (result, state) = rx.recv().map_err(packet_error)?;
        if self.dialect == astersql_parser_ast::SqlDialect::PostgreSQL {
            *self
                .state
                .lock()
                .map_err(|_| ConnError::Poisoned("session state"))? = map_protocol_state(state);
        }
        result
    }
    fn pg_copy_in_abort(&self) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyInAbort { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_copy_out_begin(
        &self,
        database: Option<String>,
        schema: Option<String>,
        table: String,
        columns: Option<Vec<(String, bool)>>,
    ) -> ConnResult<PgCopyOutDescriptor> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyOutBegin {
            database,
            schema,
            table,
            columns,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_copy_out_next_batch(&self, max_rows: usize) -> ConnResult<Vec<Vec<Value>>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyOutNextBatch {
            max_rows,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_copy_out_close(&self) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgCopyOutClose { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_active_xids(&self) -> ConnResult<Vec<u32>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgActiveXids { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_age_reference(&self) -> ConnResult<u32> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgAgeReference { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_release_xid(&self) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgReleaseXid { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_transaction_xid(&self) -> ConnResult<u32> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgTransactionXid { response: tx })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_sql_function_ddl(
        &self,
        schema: Option<String>,
        name: String,
        command: PgSqlFunctionCommand,
    ) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgSqlFunctionDdl {
            schema,
            name,
            command,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_sequence(
        &self,
        command: astersql_session::runtime::PgSequenceCommand,
    ) -> ConnResult<Option<i64>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgSequence {
            command,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)?
    }
    fn pg_schema_path(
        &self,
        path: Vec<String>,
        command: Option<astersql_session::runtime::PgSchemaCommand>,
    ) -> Option<ConnResult<Vec<String>>> {
        let (tx, rx) = mpsc::sync_channel(1);
        Some(
            self.send_request(SessionRequest::PgSchemaPath {
                path,
                command,
                response: tx,
            })
            .and_then(|_| rx.recv().map_err(packet_error)?),
        )
    }
    fn user_identity(&self) -> ConnResult<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::UserIdentity { response: tx })?;
        rx.recv().map_err(packet_error)
    }

    fn user_connection_quota(&self) -> ConnResult<(String, u32)> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::UserConnectionQuota { response: tx })?;
        rx.recv().map_err(packet_error)?
    }

    fn schema_snapshot(&self) -> Option<astersql_infoschema::SchemaRef> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::CatalogSchemaSnapshot { response: tx })
            .ok()?;
        rx.recv().ok()
    }

    fn transaction_mdl(&self) -> Option<Arc<astersql_session_sessmgr::TransactionMDL>> {
        Some(self.transaction_mdl.clone())
    }

    fn state(&self) -> SessionState {
        self.state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default()
    }

    fn set_connection_status(&self, status: i32) {
        self.connection_status.store(status, Ordering::Release);
    }

    fn wait_timeout(&self) -> Duration {
        Duration::from_secs(28_800)
    }

    fn in_transaction(&self) -> bool {
        self.state().status & 0x0001 != 0
    }

    fn pg_scram_credentials(
        &self,
        user: &str,
        peer_host: &str,
    ) -> ConnResult<astersql_privilege_privileges::PgScramCredentials> {
        let (response, result) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::PgScramCredentials {
            user: user.to_owned(),
            peer_host: peer_host.to_owned(),
            // PG TLS state currently proves encryption. Client certificates are not used.
            tls_state: self.tls_state.as_ref().map(|_| Default::default()),
            response,
        })?;
        result
            .recv()
            .map_err(packet_error)?
            .ok_or_else(|| ConnError::AccessDenied {
                user: user.to_owned(),
                host: peer_host.to_owned(),
            })
    }

    fn pg_finish_scram(&self, identity: crate::pg_scram::VerifiedScramIdentity) -> ConnResult<()> {
        let (response, result) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::BindPgScramIdentity { identity, response })?;
        let is_connection_admin = result.recv().map_err(packet_error)??;
        self.pg_connection_admin
            .store(is_connection_admin, Ordering::Release);
        Ok(())
    }

    fn pg_uses_legacy_startup_auth(&self, user: &str) -> bool {
        match self.auth_mode {
            BootstrapAuthMode::InsecureRootOnly => user == "root",
            BootstrapAuthMode::BootstrapRootAndNativeAccounts => true,
            BootstrapAuthMode::SecureUnsupported => false,
        }
    }

    fn auth_plugin_for_user(&self, _user: &str, _host: &str) -> ConnResult<String> {
        Ok(AUTH_NATIVE_PASSWORD.to_owned())
    }

    fn authenticate(&self, request: &AuthRequest) -> ConnResult<()> {
        if self.auth_mode == BootstrapAuthMode::SecureUnsupported {
            return Err(ConnError::Session(
                "secure bootstrap authentication is not implemented".to_owned(),
            ));
        }
        let allowed = matches!(
            self.auth_mode,
            BootstrapAuthMode::InsecureRootOnly | BootstrapAuthMode::BootstrapRootAndNativeAccounts
        ) && request.identity.username == "root"
            && request.auth_data.is_empty()
            && request.identity.plugin == AUTH_NATIVE_PASSWORD;
        let native =
            self.auth_mode == BootstrapAuthMode::BootstrapRootAndNativeAccounts && !allowed;
        let identity = if native {
            let (tx, rx) = mpsc::sync_channel(1);
            self.send_request(SessionRequest::VerifyNativeAccount {
                request: request.clone(),
                response: tx,
            })?;
            let verified = rx.recv().map_err(packet_error)??;
            (verified.authenticated_user, verified.authenticated_host)
        } else {
            (request.identity.username.clone(), "%".to_owned())
        };
        if allowed || native {
            let (response_tx, response_rx) = mpsc::sync_channel(1);
            self.send_request(SessionRequest::SetAuthenticatedUser {
                username: identity.0,
                login_host: request.identity.hostname.clone(),
                authenticated_host: identity.1,
                // InsecureRootOnly admits only root, matching PROCESS privilege.
                has_process_privilege: allowed,
                response: response_tx,
            })?;
            response_rx.recv().map_err(packet_error)??;
            self.pg_connection_admin.store(true, Ordering::Release);
            Ok(())
        } else {
            Err(ConnError::AccessDenied {
                user: request.identity.username.clone(),
                host: request.identity.hostname.clone(),
            })
        }
    }

    fn set_compression(&self, algorithm: CompressionAlgorithm, zstd_level: i32) {
        if let Ok(mut compression) = self.compression.lock() {
            *compression = (algorithm, zstd_level);
        }
    }

    fn set_process_info(&self, sql: &str, command: u8) {
        if let Ok(mut process_info) = self.process_info.lock() {
            *process_info = SessionProcessSnapshot {
                sql: astersql_privilege_privileges::pg_scram_sql_for_observation(sql).to_owned(),
                command,
                start_time: SystemTime::now(),
            };
        }
    }

    fn clear_process_info(&self) {
        if let Ok(mut process_info) = self.process_info.lock() {
            *process_info = SessionProcessSnapshot {
                sql: String::new(),
                command: astersql_parser_mysql::r#const::ComSleep,
                start_time: SystemTime::now(),
            };
        }
    }

    fn is_connection_admin(&self) -> bool {
        self.dialect != astersql_parser_ast::SqlDialect::PostgreSQL
            || self.pg_connection_admin.load(Ordering::Acquire)
    }

    fn execute_init_connect(&self, sql: &str) -> ConnResult<()> {
        if sql.trim().is_empty() {
            return Ok(());
        }
        self.execute_query(sql, true, &CancellationToken::new())
            .map(|_| ())
    }

    fn use_db(&self, db: &str, cancel: &CancellationToken) -> ConnResult<()> {
        self.ensure_not_cancelled(cancel)?;
        let sql = format!("USE `{}`", db.replace('`', "``"));
        self.execute_query(&sql, false, cancel)?;
        if self.dialect == astersql_parser_ast::SqlDialect::PostgreSQL {
            // PG selects the startup database only after authentication. Publish
            // its initial rows here, before any catalog reads or user transaction.
            let (tx, rx) = mpsc::sync_channel(1);
            self.send_request(SessionRequest::PgInitializeNamespaces { response: tx })?;
            rx.recv().map_err(packet_error)??;
        }
        Ok(())
    }

    fn execute_query(
        &self,
        sql: &str,
        allow_multi_statements: bool,
        cancel: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ConnError::Session("session is closed".to_owned()));
        }
        self.ensure_not_cancelled(cancel)?;
        let statements = self.split_registered_sql(sql)?;
        if !allow_multi_statements && statements.len() > 1 {
            return Err(ConnError::Session(
                "multi-statement execution is disabled".to_owned(),
            ));
        }
        if let Some(statement) = statements.last() {
            *self
                .last_statement
                .lock()
                .map_err(|_| ConnError::Poisoned("last statement"))? =
                astersql_privilege_privileges::pg_scram_sql_for_observation(statement).to_owned();
        }
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::Execute {
            statements,
            response: response_tx,
        })?;
        let (execution, state) = response_rx.recv().map_err(packet_error)?;
        if self.dialect == astersql_parser_ast::SqlDialect::PostgreSQL {
            // A failed COMMIT can end the engine transaction. Refresh before
            // returning the error so ReadyForQuery reflects that actual state.
            *self
                .state
                .lock()
                .map_err(|_| ConnError::Poisoned("session state"))? = map_protocol_state(state);
        }
        let mut results = execution?;
        for result in &mut results {
            result.response_lifecycle = Some(self.response_lifecycle()?);
        }
        if let Some(result) = results.last() {
            *self
                .state
                .lock()
                .map_err(|_| ConnError::Poisoned("session state"))? = result.state.clone();
        }
        Ok(results)
    }

    fn local_infile_path(&self, sql: &str) -> ConnResult<Option<String>> {
        // Avoid a second parse for ordinary queries. This is only a fast rejection;
        // the parser below determines the statement and file location, including comments.
        if !sql
            .as_bytes()
            .windows(4)
            .any(|word| word.eq_ignore_ascii_case(b"load"))
        {
            return Ok(None);
        }
        let Ok(statement) = astersql_parser::Parser::default().ParseOneStmt(sql, "", "") else {
            return Ok(None);
        };
        Ok(statement
            .as_any()
            .downcast_ref::<astersql_parser_ast::LoadDataStmt>()
            .filter(|load| load.FileLocRef == astersql_parser_ast::FileLocRef::Client)
            .map(|load| load.Path.clone()))
    }
    fn execute_local_infile(
        &self,
        sql: &str,
        data: Vec<u8>,
        cancel: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        self.ensure_not_cancelled(cancel)?;
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ExecuteLocalInfile {
            sql: sql.into(),
            data,
            response: tx,
        })?;
        let mut results = rx.recv().map_err(packet_error)??;
        for result in &mut results {
            result.response_lifecycle = Some(self.response_lifecycle()?);
        }
        if let Some(result) = results.last() {
            *self
                .state
                .lock()
                .map_err(|_| ConnError::Poisoned("session state"))? = result.state.clone();
        }
        Ok(results)
    }
    fn execute_query_streaming(
        &self,
        sql: &str,
        allow_multi_statements: bool,
        cancel: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ConnError::Session("session is closed".to_owned()));
        }
        self.ensure_not_cancelled(cancel)?;
        let statements = self.split_registered_sql(sql)?;
        self.in_multi_statements
            .store(statements.len() > 1, Ordering::Release);
        if !allow_multi_statements && statements.len() > 1 {
            return Err(ConnError::Session(
                "multi-statement execution is disabled".to_owned(),
            ));
        }
        self.execute_streaming_statements(statements, None)
    }

    fn split_mysql_query(
        &self,
        sql: &str,
        multi: bool,
        cancel: &CancellationToken,
    ) -> ConnResult<Option<Vec<String>>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ConnError::Session("session is closed".to_owned()));
        }
        self.ensure_not_cancelled(cancel)?;
        let statements = self.split_registered_sql(sql)?;
        self.in_multi_statements
            .store(statements.len() > 1, Ordering::Release);
        if !multi && statements.len() > 1 {
            return Err(ConnError::Session(
                "multi-statement execution is disabled".to_owned(),
            ));
        }
        if let Some((_, preceding)) = statements.split_last()
            && !preceding.is_empty()
        {
            let (tx, rx) = mpsc::sync_channel(1);
            self.send_request(SessionRequest::CaptureMysqlBatchWarnings {
                preceding_sql: preceding.join("\n; "),
                response: tx,
            })?;
            rx.recv().map_err(packet_error)??;
        }
        Ok(Some(statements))
    }

    fn execute_mysql_text_statement(
        &self,
        sql: &str,
        fallback_batch_warnings: Option<bool>,
        cancel: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ConnError::Session("session is closed".to_owned()));
        }
        self.ensure_not_cancelled(cancel)?;
        self.execute_streaming_statements(vec![sql.to_owned()], fallback_batch_warnings)
    }

    fn allows_tiflash_fallback(&self) -> ConnResult<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::AllowsTiFlashFallback { response: tx })?;
        rx.recv().map_err(packet_error)
    }

    fn set_tiflash_fallback_active(&self, active: bool) -> ConnResult<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::SetTiFlashFallbackActive {
            active,
            response: tx,
        })?;
        rx.recv().map_err(packet_error)
    }

    fn append_mysql_retry_warnings(
        &self,
        include_batch_warnings: bool,
        execution_error: Option<&ConnError>,
        timeout: Option<&ConnError>,
    ) -> ConnResult<Option<u16>> {
        let timeout = match timeout {
            Some(ConnError::TiFlashServerTimeout(message)) => Some(message.clone()),
            _ => None,
        };
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::AppendMysqlRetryWarnings {
            include_batch_warnings,
            execution_error: execution_error.map(|error| {
                (
                    crate::conn::mysql_error_code_and_state(error).0,
                    error.to_string(),
                )
            }),
            timeout,
            response: tx,
        })?;
        let count = rx.recv().map_err(packet_error)?;
        self.state
            .lock()
            .map_err(|_| ConnError::Poisoned("session state"))?
            .warning_count = count;
        Ok(Some(count))
    }

    fn field_list(&self, table: &str, wildcard: &str) -> ConnResult<Vec<ColumnInfo>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ConnError::Session("session is closed".to_owned()));
        }
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::FieldList {
            table: table.to_owned(),
            wildcard: wildcard.to_owned(),
            response: response_tx,
        })?;
        response_rx.recv().map_err(packet_error)?
    }

    fn prepare_statement(
        &self,
        sql: &str,
        cancel: &CancellationToken,
    ) -> ConnResult<PreparedMetadata> {
        self.prepare_statement_with_parameter_types(sql, &[], cancel)
    }
    fn prepare_statement_with_parameter_types(
        &self,
        sql: &str,
        parameter_oids: &[u32],
        cancel: &CancellationToken,
    ) -> ConnResult<PreparedMetadata> {
        self.ensure_not_cancelled(cancel)?;
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::Prepare {
            sql: sql.to_owned(),
            parameter_oids: parameter_oids.to_vec(),
            response: response_tx,
        })?;
        let (metadata, state) = response_rx.recv().map_err(packet_error)??;
        *self
            .state
            .lock()
            .map_err(|_| ConnError::Poisoned("session state"))? = map_protocol_state(state);
        Ok(metadata)
    }

    fn execute_prepared_statement(
        &self,
        statement_id: u32,
        arguments: &[crate::conn_stmt::BinaryParam],
        cancel: &CancellationToken,
    ) -> ConnResult<QueryResult> {
        self.ensure_not_cancelled(cancel)?;
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ExecutePrepared {
            statement_id,
            arguments: arguments.to_vec(),
            response: response_tx,
        })?;
        let mut result = response_rx.recv().map_err(packet_error)??;
        result.response_lifecycle = Some(self.response_lifecycle()?);
        *self
            .state
            .lock()
            .map_err(|_| ConnError::Poisoned("session state"))? = result.state.clone();
        Ok(result)
    }

    fn execute_prepared_streaming(
        &self,
        statement_id: u32,
        arguments: &[crate::conn_stmt::BinaryParam],
        cancel: &CancellationToken,
    ) -> ConnResult<QueryResult> {
        self.ensure_not_cancelled(cancel)?;
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ExecutePreparedStreaming {
            statement_id,
            arguments: arguments.to_vec(),
            response: response_tx,
        })?;
        let mut result = response_rx.recv().map_err(packet_error)??;
        result.response_lifecycle = Some(self.response_lifecycle()?);
        *self
            .state
            .lock()
            .map_err(|_| ConnError::Poisoned("session state"))? = result.state.clone();
        Ok(result)
    }

    fn close_prepared_statement(&self, statement_id: u32) -> ConnResult<()> {
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ClosePrepared {
            statement_id,
            response: response_tx,
        })?;
        response_rx.recv().map_err(packet_error)?
    }

    fn execute_command(
        &self,
        command: Command,
        _payload: &[u8],
        _cancel: &CancellationToken,
    ) -> ConnResult<Option<QueryResult>> {
        Err(ConnError::UnsupportedCommand(command as u8))
    }

    #[cfg(test)]
    fn stmt_retry_fault_for_test(
        &self,
        operation: &'static str,
        timeouts: Vec<usize>,
        errors: Vec<usize>,
    ) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::SetStmtRetryFault {
            operation,
            timeouts,
            errors,
            response: tx,
        })
        .unwrap();
        rx.recv().unwrap();
    }

    #[cfg(test)]
    fn tiflash_enabled_for_test(&self) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::TiFlashEnabled { response: tx })
            .unwrap();
        rx.recv().unwrap()
    }

    #[cfg(test)]
    fn result_fault_for_test(
        &self,
        operation: &'static str,
        at: usize,
        delay: Duration,
        fail: bool,
    ) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::SetResultFault {
            operation,
            at,
            delay,
            fail,
            response: tx,
        })
        .unwrap();
        rx.recv().unwrap();
    }
    #[cfg(test)]
    fn result_events_for_test(&self) -> Vec<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::ResultEvents { response: tx })
            .unwrap();
        rx.recv().unwrap()
    }

    #[cfg(test)]
    fn protocol_write_duration_for_test(&self) -> Duration {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::WriteDuration { response: tx })
            .unwrap();
        rx.recv().unwrap()
    }

    fn finish_protocol_response(&self, write_duration: Duration) {
        if let Ok(Some(sender)) = self.requests.lock().map(|requests| requests.clone()) {
            let (response_tx, response_rx) = mpsc::sync_channel(1);
            if sender
                .send(SessionRequest::FinishProtocolResponse {
                    write_duration,
                    response: response_tx,
                })
                .is_ok()
            {
                let _ = response_rx.recv();
            }
        }
    }

    fn set_connection_alive_probe(&self, probe: Option<ConnectionAliveProbe>) {
        self.cancellation.IsConnectionAlive.Store(probe);
    }

    fn set_pg_result_tracker(
        &self,
        tracker: Option<Arc<crate::pg_result::PgResultMaterializationTracker>>,
    ) {
        *self
            .pg_result_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tracker;
    }

    fn change_user(&self, _payload: &[u8], _cancel: &CancellationToken) -> ConnResult<()> {
        Err(ConnError::UnsupportedCommand(Command::ChangeUser as u8))
    }

    fn reset_connection(&self, cancel: &CancellationToken) -> ConnResult<()> {
        self.ensure_not_cancelled(cancel)?;
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.send_request(SessionRequest::Reset {
            response: response_tx,
        })?;
        let protocol_state = response_rx.recv().map_err(packet_error)??;
        *self
            .state
            .lock()
            .map_err(|_| ConnError::Poisoned("session state"))? =
            map_protocol_state(protocol_state);
        self.cancellation.Reset();
        self.cancel_requested.store(false, Ordering::Release);
        self.last_statement
            .lock()
            .map_err(|_| ConnError::Poisoned("last statement"))?
            .clear();
        Ok(())
    }

    #[cfg(test)]
    fn sql_killer_for_test(&self) -> Option<Arc<SQLKiller>> {
        Some(self.cancellation.clone())
    }

    fn finish_query_cancellation(&self) {
        self.cancellation.Reset();
        self.cancel_requested.store(false, Ordering::Release);
    }

    fn cancel(&self) {
        self.cancel_requested.store(true, Ordering::Release);
        self.cancellation.SendKillSignal(QueryInterrupted);
    }

    fn close(&self) -> ConnResult<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.cancel();
        if let Some(sender) = self
            .requests
            .lock()
            .map_err(|_| ConnError::Poisoned("session requests"))?
            .take()
        {
            let _ = sender.send(SessionRequest::Shutdown);
        }
        if let Some(worker) = self
            .worker
            .lock()
            .map_err(|_| ConnError::Poisoned("session worker"))?
            .take()
        {
            worker
                .join()
                .map_err(|_| ConnError::Session("session worker panicked".to_owned()))?;
        }
        Ok(())
    }

    fn last_statement(&self) -> String {
        self.last_statement
            .lock()
            .map(|statement| statement.clone())
            .unwrap_or_default()
    }

    fn process_snapshot(&self) -> SessionProcessSnapshot {
        self.process_info
            .lock()
            .map(|process| process.clone())
            .unwrap_or_else(|error| error.into_inner().clone())
    }
}
