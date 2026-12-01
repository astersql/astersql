// Copyright 2026 AsterSQL.
use crate::conn::{ConnResult, ConnectionDomain, SessionDriver, TiDBContext, TlsState};
use crate::pg_conn::PgService;
use crate::pg_transport::PgDeadlineIo;
use crate::runtime::{BootstrapAuthMode, CanonicalConnectionDomain, ConcreteSessionDriver};
use crate::server::{Domain, Server, ServerConfig, ServerDriver, StatusConfig};
use astersql_parser_ast::SqlDialect;
use astersql_session::runtime::{ConcreteSession, CreateAnalyzeSession};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{CertificateError, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::collections::HashSet;
use std::io::{self, IoSlice, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

struct ListenerDriver;

impl ServerDriver for ListenerDriver {
    fn name(&self) -> &str {
        "tidb"
    }
}

impl Domain for ListenerDriver {
    fn server_id(&self) -> u64 {
        1
    }

    fn start_timestamp(&self) -> i64 {
        1
    }
}

// Observe the transport handoff and delegate session opening, authentication
// and SQL execution to the production session driver.
pub(super) struct ObservedDriver {
    inner: ConcreteSessionDriver,
    opened: Mutex<Vec<Option<TlsState>>>,
    contexts: Mutex<Vec<Weak<dyn TiDBContext>>>,
}

impl ObservedDriver {
    pub(super) fn new(inner: ConcreteSessionDriver) -> Self {
        Self {
            inner,
            opened: Mutex::new(Vec::new()),
            contexts: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn session_counts(&self) -> (usize, usize, usize) {
        let opened = self.opened.lock().unwrap();
        let contexts = self.contexts.lock().unwrap();
        (
            opened.len(),
            opened.iter().filter(|state| state.is_some()).count(),
            contexts
                .iter()
                .filter(|ctx| ctx.strong_count() != 0)
                .count(),
        )
    }

    pub(super) fn latest_context(&self) -> Arc<dyn TiDBContext> {
        self.contexts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .upgrade()
            .unwrap()
    }
}

impl SessionDriver for ObservedDriver {
    fn open_ctx(
        &self,
        id: u64,
        capability: u32,
        collation: u8,
        database: &str,
        tls: Option<&TlsState>,
    ) -> ConnResult<Arc<dyn TiDBContext>> {
        self.inner
            .open_ctx(id, capability, collation, database, tls)
    }

    fn open_ctx_with_dialect(
        &self,
        id: u64,
        capability: u32,
        collation: u8,
        database: &str,
        tls: Option<&TlsState>,
        dialect: SqlDialect,
    ) -> ConnResult<Arc<dyn TiDBContext>> {
        self.opened.lock().unwrap().push(tls.cloned());
        let context = self
            .inner
            .open_ctx_with_dialect(id, capability, collation, database, tls, dialect)?;
        self.contexts.lock().unwrap().push(Arc::downgrade(&context));
        Ok(context)
    }
}

pub(super) struct ObservedConnectionDomain {
    inner: Arc<CanonicalConnectionDomain>,
    allocated: Mutex<HashSet<u64>>,
}

impl ObservedConnectionDomain {
    pub(super) fn new(inner: Arc<CanonicalConnectionDomain>) -> Self {
        Self {
            inner,
            allocated: Mutex::new(HashSet::new()),
        }
    }

    pub(super) fn allocated_count(&self) -> usize {
        self.allocated.lock().unwrap().len()
    }
}

impl ConnectionDomain for ObservedConnectionDomain {
    fn next_connection_id(&self) -> u64 {
        let id = self.inner.next_connection_id();
        assert!(self.allocated.lock().unwrap().insert(id));
        id
    }

    fn release_connection_id(&self, id: u64) {
        self.inner.release_connection_id(id);
        assert!(self.allocated.lock().unwrap().remove(&id));
    }
}

pub(super) struct CertificateDirectory(pub(super) PathBuf);

impl Drop for CertificateDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl CertificateDirectory {
    fn new() -> Self {
        let mut suffix = [0; 8];
        rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(&mut suffix)
            .unwrap();
        let path = std::env::temp_dir().join(format!("pg-tls-{:016x}", u64::from_be_bytes(suffix)));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).unwrap();
        Self(path)
    }

    fn openssl(&self, args: &[&str]) {
        let output = Command::new("openssl")
            .current_dir(&self.0)
            .args(args)
            .output()
            .expect("run openssl to generate the temporary TLS fixture");
        assert!(
            output.status.success(),
            "openssl {} failed with {}",
            args[0],
            output.status
        );
    }

    pub(super) fn self_signed() -> Self {
        let directory = Self::new();
        directory.openssl(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
            "key.pem",
            "-out",
            "cert.pem",
        ]);
        directory
    }

    pub(super) fn ca_chain() -> Self {
        let directory = Self::new();
        for name in ["root", "other-root"] {
            directory.openssl(&[
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "7",
                "-subj",
                &format!("/CN={name}"),
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign",
                "-keyout",
                &format!("{name}.key"),
                "-out",
                &format!("{name}.pem"),
            ]);
        }
        for (name, hostname) in [("intermediate", "Test Intermediate"), ("leaf", "localhost")] {
            directory.openssl(&[
                "req",
                "-new",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-subj",
                &format!("/CN={hostname}"),
                "-keyout",
                &format!("{name}.key"),
                "-out",
                &format!("{name}.csr"),
            ]);
        }
        directory.write(
            "intermediate.ext",
            b"basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign\nsubjectKeyIdentifier=hash\n",
        );
        directory.openssl(&[
            "x509",
            "-req",
            "-in",
            "intermediate.csr",
            "-CA",
            "root.pem",
            "-CAkey",
            "root.key",
            "-CAcreateserial",
            "-days",
            "5",
            "-extfile",
            "intermediate.ext",
            "-out",
            "intermediate.pem",
        ]);

        directory.write("index.txt", b"");
        directory.write("serial", b"01\n");
        directory.write(
            "ca.cnf",
            b"[ca]\ndefault_ca=issuer\n[issuer]\ndatabase=index.txt\nserial=serial\nnew_certs_dir=.\n\
              certificate=intermediate.pem\nprivate_key=intermediate.key\ndefault_md=sha256\n\
              default_days=2\nunique_subject=no\npolicy=subject\nx509_extensions=server\n\
              [subject]\ncommonName=supplied\n[server]\nbasicConstraints=critical,CA:FALSE\n\
              keyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost\n",
        );
        directory.openssl(&[
            "ca", "-batch", "-notext", "-config", "ca.cnf", "-in", "leaf.csr", "-out", "leaf.pem",
        ]);
        directory.openssl(&[
            "ca",
            "-batch",
            "-notext",
            "-config",
            "ca.cnf",
            "-startdate",
            "20000101000000Z",
            "-enddate",
            "20010101000000Z",
            "-in",
            "leaf.csr",
            "-out",
            "expired.pem",
        ]);
        directory
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    pub(super) fn install_chain(&self, leaf: &str, include_intermediate: bool) {
        let mut chain = std::fs::read(self.0.join(leaf)).unwrap();
        if include_intermediate {
            chain.extend(std::fs::read(self.0.join("intermediate.pem")).unwrap());
        }
        self.write("chain.pem", &chain);
    }
}

struct RunningPg(Arc<PgService>);

impl Drop for RunningPg {
    fn drop(&mut self) {
        self.0.close();
    }
}

pub(super) struct RunningServer(pub(super) Arc<Server>);

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
}

fn request_tls(socket: &mut TcpStream) {
    socket.write_all(SSL_REQUEST_FRAME).unwrap();
    expect_negotiation_byte(socket, b'S');
}

const SSL_REQUEST_FRAME: &[u8; 8] = b"\0\0\0\x08\x04\xd2\x16\x2f";
const GSS_REQUEST_FRAME: &[u8; 8] = b"\0\0\0\x08\x04\xd2\x16\x30";

fn expect_negotiation_byte(socket: &mut TcpStream, expected: u8) {
    let mut response = [0];
    socket.read_exact(&mut response).unwrap();
    assert_eq!(response, [expected], "unexpected encryption response");
}

fn startup(version: u32, user: &str) -> Vec<u8> {
    let parameters = [
        b"user\0",
        user.as_bytes(),
        b"\0database\0pg_tls_fixture\0\0",
    ]
    .concat();
    [
        &((parameters.len() + 8) as u32).to_be_bytes()[..],
        &version.to_be_bytes(),
        &parameters,
    ]
    .concat()
}

fn send(stream: &mut impl Write, tag: u8, body: &[u8]) {
    stream.write_all(&[tag]).unwrap();
    stream
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
}

fn receive(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut header = [0; 5];
    stream.read_exact(&mut header).unwrap();
    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
    assert!((4..1 << 20).contains(&len));
    let mut body = vec![0; len - 4];
    stream.read_exact(&mut body).unwrap();
    (header[0], body)
}

pub(super) fn tls_connect(
    addr: SocketAddr,
    config: &Arc<ClientConfig>,
) -> StreamOwned<ClientConnection, TcpStream> {
    let (connection, socket) = begin_tls(addr, config, "localhost");
    complete_tls(connection, socket)
}

fn complete_tls(
    mut connection: ClientConnection,
    mut socket: TcpStream,
) -> StreamOwned<ClientConnection, TcpStream> {
    while connection.is_handshaking() {
        connection.complete_io(&mut socket).unwrap();
    }
    StreamOwned::new(connection, socket)
}

fn begin_tls(
    addr: SocketAddr,
    config: &Arc<ClientConfig>,
    hostname: &'static str,
) -> (ClientConnection, TcpStream) {
    let mut socket = connect(addr);
    request_tls(&mut socket);
    let connection =
        ClientConnection::new(config.clone(), ServerName::try_from(hostname).unwrap()).unwrap();
    (connection, socket)
}

#[track_caller]
fn assert_error(stream: &mut impl Read, state: &[u8]) {
    let (tag, body) = receive(stream);
    assert_eq!(tag, b'E');
    assert!(body.split(|byte| *byte == 0).any(|field| field == state));
    assert_tls_closed(stream);
}

fn assert_tls_closed(stream: &mut impl Read) {
    assert_eq!(
        stream.read(&mut [0]).unwrap(),
        0,
        "no further PostgreSQL frames"
    );
}

pub(super) fn client_config(root: &Path) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(root).unwrap())
        .unwrap();
    Arc::new(
        ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

pub(super) fn listener_config(cert: &Path, key: &Path) -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        postgres_port: Some(0),
        sql_tls_certificate: Some(cert.to_str().unwrap().into()),
        sql_tls_key: Some(key.to_str().unwrap().into()),
        status: StatusConfig {
            report_status: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn start_server(config: ServerConfig) -> (RunningServer, Arc<ObservedDriver>) {
    let (driver, domain) = observed_runtime(BootstrapAuthMode::InsecureRootOnly);
    (
        start_server_with_runtime(config, driver.clone(), domain),
        driver,
    )
}

pub(super) fn start_server_with_runtime(
    config: ServerConfig,
    driver: Arc<ObservedDriver>,
    domain: Arc<dyn ConnectionDomain>,
) -> RunningServer {
    let server = RunningServer(Server::new_test(config, Arc::new(ListenerDriver)));
    server.0.set_connection_runtime(driver, domain).unwrap();
    server.0.run(Arc::new(ListenerDriver)).unwrap();
    server
}

fn observed_runtime(
    auth_mode: BootstrapAuthMode,
) -> (Arc<ObservedDriver>, Arc<CanonicalConnectionDomain>) {
    let (domain, _) = CreateAnalyzeSession().unwrap();
    // Startup resolves real PostgreSQL namespace facts before ReadyForQuery.
    let mut admin = ConcreteSession::new_with_dialect(domain.clone(), SqlDialect::PostgreSQL);
    admin.SetAuthenticatedUser("root".into(), true);
    admin.execute("CREATE DATABASE pg_tls_fixture").unwrap();
    let driver = Arc::new(ObservedDriver::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        auth_mode,
    )));
    (driver, Arc::new(CanonicalConnectionDomain::new(domain)))
}

#[test]
fn pg15_tls_negotiation() {
    let certificates = CertificateDirectory::self_signed();
    let cert = certificates.0.join("cert.pem");
    let key = certificates.0.join("key.pem");
    let client = client_config(&cert);
    let config = listener_config(&cert, &key);
    let (server, driver) = start_server(config.clone());
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    let wait_for_socket_cleanup = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.resource_counts().1 != 0 {
            assert!(Instant::now() < deadline, "PG socket cleanup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(service.resource_counts().0, 0);
    };

    for packet in [&SSL_REQUEST_FRAME[..3], &SSL_REQUEST_FRAME[..7]] {
        let mut socket = connect(addr);
        socket.write_all(packet).unwrap();
        socket.shutdown(Shutdown::Write).unwrap();
        assert_error(&mut socket, b"C08P01");
        wait_for_socket_cleanup();
    }
    let mut socket = connect(addr);
    socket.write_all(GSS_REQUEST_FRAME).unwrap();
    expect_negotiation_byte(&mut socket, b'N');
    socket.write_all(GSS_REQUEST_FRAME).unwrap();
    assert_error(&mut socket, b"C08P01");
    wait_for_socket_cleanup();

    for request in [SSL_REQUEST_FRAME, GSS_REQUEST_FRAME] {
        let mut stream = tls_connect(addr, &client);
        stream.write_all(request).unwrap();
        assert_error(&mut stream, b"C08P01");
        wait_for_socket_cleanup();
    }

    let mut socket = connect(addr);
    let mut connection =
        ClientConnection::new(client.clone(), ServerName::try_from("localhost").unwrap()).unwrap();
    assert!(connection.write_tls(&mut socket).unwrap() > 0);
    // A direct ClientHello cannot advance the connection into the TLS phase.
    let (tag, body) = receive(&mut socket);
    assert_eq!(tag, b'E');
    assert!(
        body.split(|byte| *byte == 0)
            .any(|field| field == b"C08P01")
    );
    match socket.read(&mut [0]) {
        Ok(0) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        result => panic!("expected closure after direct ClientHello, got {result:?}"),
    }
    wait_for_socket_cleanup();

    for length in [7u32, (crate::pg_protocol::MAX_STARTUP_LENGTH + 1) as u32] {
        let mut socket = connect(addr);
        socket.write_all(&length.to_be_bytes()).unwrap();
        assert_error(&mut socket, b"C08P01");
        wait_for_socket_cleanup();
    }
    for request in [SSL_REQUEST_FRAME, GSS_REQUEST_FRAME] {
        let mut socket = connect(addr);
        let mut frame = *request;
        frame[..4].copy_from_slice(&9u32.to_be_bytes());
        socket.write_all(&[&frame[..], b"\0"].concat()).unwrap();
        assert_error(&mut socket, b"C08P01");
        wait_for_socket_cleanup();

        let mut socket = connect(addr);
        // Once the special request code arrives, no payload is needed to
        // reject this length. Keep the write half open to prove it.
        socket.write_all(&frame).unwrap();
        assert_error(&mut socket, b"C08P01");
        wait_for_socket_cleanup();
    }
    assert!(driver.opened.lock().unwrap().is_empty());

    let (plain, plain_driver) = start_server(ServerConfig {
        sql_tls_certificate: None,
        sql_tls_key: None,
        ..config
    });
    let plain_service = plain.0.postgres_service_for_test();
    let mut socket = connect(plain.0.postgres_listener_addr().unwrap());
    socket.write_all(SSL_REQUEST_FRAME).unwrap();
    expect_negotiation_byte(&mut socket, b'N');
    socket.write_all(SSL_REQUEST_FRAME).unwrap();
    assert_error(&mut socket, b"C08P01");
    assert!(plain_driver.opened.lock().unwrap().is_empty());
    plain.0.close();
    assert_eq!(plain_service.resource_counts(), (0, 0, 0));

    for after_gss in [false, true] {
        let mut socket = connect(addr);
        if after_gss {
            socket.write_all(GSS_REQUEST_FRAME).unwrap();
            expect_negotiation_byte(&mut socket, b'N');
        }
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        for fragment in [&SSL_REQUEST_FRAME[..3], &SSL_REQUEST_FRAME[3..7]] {
            socket.write_all(fragment).unwrap();
            let error = socket.read(&mut [0]).unwrap_err();
            assert!(matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ));
        }
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.write_all(&SSL_REQUEST_FRAME[7..]).unwrap();
        expect_negotiation_byte(&mut socket, b'S');
        let connection =
            ClientConnection::new(client.clone(), ServerName::try_from("localhost").unwrap())
                .unwrap();
        let mut stream = complete_tls(connection, socket);
        let before = driver.opened.lock().unwrap().len();
        assert_eq!(service.resource_counts().0, 0);
        stream.write_all(&startup(196610, "root")).unwrap();
        assert_eq!(receive(&mut stream), (b'R', vec![0; 4]));
        for _ in 0..6 {
            assert_eq!(receive(&mut stream).0, b'S');
        }
        assert_eq!(receive(&mut stream).0, b'K');
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
        assert!(matches!(
            &driver.opened.lock().unwrap()[before..],
            [Some(_)]
        ));
        assert_eq!(service.resource_counts().0, 1);
        send(&mut stream, b'Q', b"SELECT 1\0");
        assert_eq!(receive(&mut stream).0, b'T');
        assert_eq!(receive(&mut stream), (b'D', vec![0, 1, 0, 0, 0, 1, b'1']));
        assert_eq!(receive(&mut stream), (b'C', b"SELECT 1\0".to_vec()));
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
        send(&mut stream, b'X', b"");
        assert_tls_closed(&mut stream);
        wait_for_socket_cleanup();
    }
    server.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert!(TcpStream::connect(addr).is_err());
    let path = certificates.0.clone();
    drop(certificates);
    assert!(!path.exists(), "temporary TLS fixture was not removed");
}

#[test]
fn pg15_tls_no_downgrade() {
    let certificates = CertificateDirectory::self_signed();
    let cert = certificates.0.join("cert.pem");
    let key = certificates.0.join("key.pem");
    let client = client_config(&cert);
    let tls = Server::new_test(listener_config(&cert, &key), Arc::new(ListenerDriver))
        .sql_tls_config()
        .unwrap();
    let start = |tls_config: Option<Arc<rustls::ServerConfig>>, auth_mode| {
        let (driver, domain) = observed_runtime(auth_mode);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let service =
            PgService::start_with_tls(listener, driver.clone(), domain, true, move || {
                tls_config.clone()
            })
            .unwrap();
        assert_eq!(service.resource_counts(), (0, 0, 0));
        (RunningPg(service), driver, addr)
    };
    let assert_idle = |service: &PgService| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.resource_counts().1 != 0 {
            assert!(Instant::now() < deadline, "PG socket cleanup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(service.resource_counts().0, 0, "cancel registry");
    };

    let (without_tls, driver, addr) = start(None, BootstrapAuthMode::InsecureRootOnly);
    let mut socket = connect(addr);
    socket.write_all(SSL_REQUEST_FRAME).unwrap();
    expect_negotiation_byte(&mut socket, b'N');
    socket.write_all(&startup(196610, "root")).unwrap();
    assert_error(&mut socket, b"C08004");
    assert_idle(&without_tls.0);
    assert!(driver.opened.lock().unwrap().is_empty());
    without_tls.0.close();
    assert_eq!(without_tls.0.resource_counts(), (0, 0, 0));

    // Deliberately configure the real driver to accept the isolated development
    // account so a transport bypass would open a session and could admit root.
    let (with_tls, driver, addr) = start(Some(tls.clone()), BootstrapAuthMode::InsecureRootOnly);
    let mut socket = connect(addr);
    socket.write_all(&startup(196610, "root")).unwrap();
    assert_error(&mut socket, b"C08004");
    assert_idle(&with_tls.0);
    assert!(driver.opened.lock().unwrap().is_empty());

    let mut socket = connect(addr);
    request_tls(&mut socket);
    socket.write_all(&startup(196610, "root")).unwrap();
    let mut response = Vec::new();
    if let Err(error) = socket.read_to_end(&mut response) {
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }
    if !response.is_empty() {
        // A failed handshake may send a fatal TLS alert, followed by closure.
        // Any PostgreSQL frame before or after that alert would be a downgrade.
        assert_eq!(response.len(), 7);
        assert_eq!(response[0], 21);
        assert_eq!(&response[3..6], &[0, 2, 2]);
    }
    assert_idle(&with_tls.0);
    assert!(driver.opened.lock().unwrap().is_empty());

    let mut stream = tls_connect(addr, &client);
    assert!(driver.opened.lock().unwrap().is_empty());
    stream.write_all(&startup(196610, "root")).unwrap();
    assert_eq!(receive(&mut stream), (b'R', vec![0; 4]));
    for _ in 0..6 {
        assert_eq!(receive(&mut stream).0, b'S');
    }
    let (tag, key) = receive(&mut stream);
    assert_eq!((tag, key.len()), (b'K', 36));
    assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
    assert!(matches!(&driver.opened.lock().unwrap()[..], [Some(_)]));
    assert_eq!(with_tls.0.resource_counts().0, 1);
    send(&mut stream, b'Q', b"SELECT 1\0");
    assert_eq!(receive(&mut stream).0, b'T');
    assert_eq!(receive(&mut stream), (b'D', vec![0, 1, 0, 0, 0, 1, b'1']));
    assert_eq!(receive(&mut stream), (b'C', b"SELECT 1\0".to_vec()));
    assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
    send(&mut stream, b'X', b"");
    assert_tls_closed(&mut stream);
    assert_idle(&with_tls.0);
    with_tls.0.close();
    assert_eq!(with_tls.0.resource_counts(), (0, 0, 0));

    let (secure, driver, addr) = start(Some(tls), BootstrapAuthMode::SecureUnsupported);
    let mut stream = tls_connect(addr, &client);
    assert!(driver.opened.lock().unwrap().is_empty());
    stream.write_all(&startup(196610, "root")).unwrap();
    crate::pg_conn_test::assert_unavailable_scram_account(&mut stream);
    assert!(matches!(&driver.opened.lock().unwrap()[..], [Some(_)]));
    assert_idle(&secure.0);
    secure.0.close();
    assert_eq!(secure.0.resource_counts(), (0, 0, 0));
    assert!(TcpStream::connect(addr).is_err());

    let path = certificates.0.clone();
    drop(certificates);
    assert!(!path.exists(), "temporary TLS fixture was not removed");
}

#[test]
fn pg15_tls_stream_startup_and_queries() {
    let certificates = CertificateDirectory::self_signed();
    let cert = certificates.0.join("cert.pem");
    let key = certificates.0.join("key.pem");
    let client = client_config(&cert);
    let (server, driver) = start_server(listener_config(&cert, &key));
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));

    // A startup packet sent after S without TLS must die before opening a session.
    let mut rejected = connect(addr);
    request_tls(&mut rejected);
    rejected.write_all(&startup(196610, "root")).unwrap();
    let mut first = [0];
    match rejected.read(&mut first) {
        Ok(0) => {}
        Ok(1) => assert_eq!(
            first,
            [21],
            "only a TLS alert is valid before the handshake completes"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        result => panic!("expected TLS alert or socket closure, got {result:?}"),
    }
    assert!(driver.opened.lock().unwrap().is_empty());
    drop(rejected);

    // Framing errors returned to the worker must also be written through TLS.
    let mut malformed = tls_connect(addr, &client);
    malformed.write_all(&4u32.to_be_bytes()).unwrap();
    assert_error(&mut malformed, b"C08P01");
    assert!(driver.opened.lock().unwrap().is_empty());

    let mut invalid = tls_connect(addr, &client);
    assert!(driver.opened.lock().unwrap().is_empty());
    invalid.write_all(&startup(196610, "intruder")).unwrap();
    crate::pg_conn_test::assert_unavailable_scram_account(&mut invalid);

    for (version, key_len) in [(196608, 8), (196610, 36)] {
        let mut stream = tls_connect(addr, &client);
        let before_startup = driver.opened.lock().unwrap().len();
        let tls = TlsState {
            version: stream.conn.protocol_version().unwrap().into(),
            cipher_suite: stream
                .conn
                .negotiated_cipher_suite()
                .unwrap()
                .suite()
                .into(),
        };
        stream.write_all(&startup(version, "root")).unwrap();
        assert_eq!(receive(&mut stream), (b'R', vec![0; 4]));
        for _ in 0..6 {
            assert_eq!(receive(&mut stream).0, b'S');
        }
        let (tag, key) = receive(&mut stream);
        assert_eq!((tag, key.len()), (b'K', key_len));
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
        assert_eq!(service.resource_counts().0, 1);
        assert_eq!(
            &driver.opened.lock().unwrap()[before_startup..],
            &[Some(tls)]
        );

        send(&mut stream, b'Q', b"SELECT 1 AS value\0");
        let row_description = receive(&mut stream);
        assert_eq!(row_description.0, b'T');
        assert!(row_description.1[2..].starts_with(b"value\0"));
        assert_eq!(receive(&mut stream), (b'D', vec![0, 1, 0, 0, 0, 1, b'1']));
        assert_eq!(receive(&mut stream), (b'C', b"SELECT 1\0".to_vec()));
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));

        send(&mut stream, b'P', b"\0SELECT 2 AS value\0\0\0");
        send(&mut stream, b'B', &[0; 8]);
        send(&mut stream, b'D', b"P\0");
        send(&mut stream, b'E', &[0; 5]);
        send(&mut stream, b'S', b"");
        assert_eq!(receive(&mut stream), (b'1', vec![]));
        assert_eq!(receive(&mut stream), (b'2', vec![]));
        assert_eq!(receive(&mut stream), row_description);
        assert_eq!(receive(&mut stream), (b'D', vec![0, 1, 0, 0, 0, 1, b'2']));
        assert_eq!(receive(&mut stream), (b'C', b"SELECT 1\0".to_vec()));
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
        send(&mut stream, b'X', b"");
        assert_tls_closed(&mut stream);
    }

    let mut pending = connect(addr);
    request_tls(&mut pending);
    assert_eq!(service.resource_counts().0, 0);
    let start = Instant::now();
    server.0.close();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(pending.read(&mut [0]).unwrap(), 0);
    assert!(TcpStream::connect(addr).is_err());
    assert_eq!(service.resource_counts(), (0, 0, 0));
}

#[test]
fn pg15_tls_shutdown_releases_all_connection_stages() {
    let certificates = CertificateDirectory::self_signed();
    let cert = certificates.0.join("cert.pem");
    let key = certificates.0.join("key.pem");
    let client = client_config(&cert);
    let config = listener_config(&cert, &key);
    let (driver, domain) = observed_runtime(BootstrapAuthMode::InsecureRootOnly);
    let domain = Arc::new(ObservedConnectionDomain::new(domain));
    let start = || start_server_with_runtime(config.clone(), driver.clone(), domain.clone());
    let assert_released = |service: &PgService| {
        assert_eq!(service.resource_counts(), (0, 0, 0));
        assert!(domain.allocated.lock().unwrap().is_empty());
        assert!(
            driver
                .contexts
                .lock()
                .unwrap()
                .iter()
                .all(|context| context.upgrade().is_none()),
            "shared session contexts are still owned"
        );
    };
    let authenticate = |addr| {
        let mut stream = tls_connect(addr, &client);
        stream.write_all(&startup(196610, "root")).unwrap();
        assert_eq!(receive(&mut stream), (b'R', vec![0; 4]));
        for _ in 0..6 {
            assert_eq!(receive(&mut stream).0, b'S');
        }
        let (tag, key) = receive(&mut stream);
        assert_eq!((tag, key.len()), (b'K', 36));
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
        stream
    };

    let server = start();
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_released(&service);

    let mut authenticated = authenticate(addr);
    for (sql, tag, status) in [
        (
            &b"CREATE TABLE public.tls_shutdown_rows (id INT PRIMARY KEY)\0"[..],
            &b"CREATE TABLE\0"[..],
            b'I',
        ),
        (b"BEGIN\0", b"BEGIN\0", b'T'),
        (
            b"INSERT INTO public.tls_shutdown_rows VALUES (1)\0",
            b"INSERT 0 1\0",
            b'T',
        ),
    ] {
        send(&mut authenticated, b'Q', sql);
        assert_eq!(receive(&mut authenticated), (b'C', tag.to_vec()));
        assert_eq!(receive(&mut authenticated), (b'Z', vec![status]));
    }

    let mut awaiting_ssl = connect(addr);
    // A refused GSS probe proves the worker accepted the socket and is
    // waiting for the next negotiation packet, here an SSLRequest.
    awaiting_ssl.write_all(GSS_REQUEST_FRAME).unwrap();
    expect_negotiation_byte(&mut awaiting_ssl, b'N');

    let (mut handshake, mut handshaking) = begin_tls(addr, &client, "localhost");
    let mut client_hello = Vec::new();
    handshake.write_tls(&mut client_hello).unwrap();
    // Keep the server blocked on a real, incomplete ClientHello after S.
    handshaking.write_all(&client_hello[..3]).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while service.resource_counts() != (1, 3, 3) {
        assert!(Instant::now() < deadline, "expected all three PG workers");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(domain.allocated.lock().unwrap().len(), 3);
    assert!(matches!(&driver.opened.lock().unwrap()[..], [Some(_)]));
    assert!(driver.contexts.lock().unwrap()[0].upgrade().is_some());

    let started = Instant::now();
    server.0.close();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown must interrupt the blocked sockets before the handshake deadline"
    );
    assert_tls_closed(&mut awaiting_ssl);
    assert_tls_closed(&mut handshaking);
    match authenticated.read(&mut [0]) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            ) => {}
        result => panic!("authenticated TLS socket did not close: {result:?}"),
    }
    assert!(server.0.postgres_listener_addr().is_none());
    assert!(TcpStream::connect(addr).is_err());
    assert_released(&service);
    server.0.close();
    service.close();
    assert_released(&service);
    assert_eq!(driver.contexts.lock().unwrap().len(), 1);

    // Restart against the same kernel and storage to verify the uncommitted
    // write was rolled back and both rejection and normal termination clean up.
    let restarted = start();
    let addr = restarted.0.postgres_listener_addr().unwrap();
    let service = restarted.0.postgres_service_for_test();
    assert_released(&service);
    let mut rejected = tls_connect(addr, &client);
    rejected.write_all(&startup(196610, "intruder")).unwrap();
    crate::pg_conn_test::assert_unavailable_scram_account(&mut rejected);

    let mut healthy = authenticate(addr);
    send(
        &mut healthy,
        b'Q',
        b"SELECT id FROM public.tls_shutdown_rows\0",
    );
    assert_eq!(receive(&mut healthy).0, b'T');
    assert_eq!(receive(&mut healthy), (b'C', b"SELECT 0\0".to_vec()));
    assert_eq!(receive(&mut healthy), (b'Z', b"I".to_vec()));
    send(&mut healthy, b'X', b"");
    assert_tls_closed(&mut healthy);
    restarted.0.close();
    assert_released(&service);
    assert_eq!(driver.contexts.lock().unwrap().len(), 3);
}

#[test]
fn pg15_tls_certificate_chain_and_hostname() {
    let certificates = CertificateDirectory::ca_chain();
    let chain = certificates.0.join("chain.pem");
    let key = certificates.0.join("leaf.key");
    certificates.install_chain("leaf.pem", true);

    let wrong_key = certificates.0.join("intermediate.key");
    let error = Server::new(
        listener_config(&chain, &wrong_key),
        Arc::new(ListenerDriver),
    )
    .err()
    .expect("SQL TLS configuration must reject a mismatched private key");
    assert!(error.contains("KeyMismatch"), "expected TLS key mismatch");

    let trusted = client_config(&certificates.0.join("root.pem"));
    let untrusted = client_config(&certificates.0.join("other-root.pem"));
    let (server, driver) = start_server(listener_config(&chain, &key));
    let addr = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));

    let expected_chain = ["leaf.pem", "intermediate.pem"]
        .map(|name| CertificateDer::from_pem_file(certificates.0.join(name)).unwrap());
    // A completed worker's join handle is reaped on the next accept or close.
    let wait_for_connection_cleanup = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (sessions, sockets, _) = service.resource_counts();
            if (sessions, sockets) == (0, 0) {
                break;
            }
            assert!(Instant::now() < deadline, "PG connection cleanup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let assert_healthy_startup = |version, key_len| {
        let mut stream = tls_connect(addr, &trusted);
        assert!(
            stream.conn.peer_certificates() == Some(expected_chain.as_slice()),
            "the PG listener must send the leaf and its intermediate in order"
        );
        let before_startup = driver.opened.lock().unwrap().len();
        stream.write_all(&startup(version, "root")).unwrap();
        assert_eq!(receive(&mut stream), (b'R', vec![0; 4]));
        for _ in 0..6 {
            assert_eq!(receive(&mut stream).0, b'S');
        }
        let (tag, key) = receive(&mut stream);
        assert_eq!((tag, key.len()), (b'K', key_len));
        assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
        assert!(matches!(
            &driver.opened.lock().unwrap()[before_startup..],
            [Some(_)]
        ));
        assert_eq!(service.resource_counts().0, 1);
        send(&mut stream, b'X', b"");
        assert_tls_closed(&mut stream);
        wait_for_connection_cleanup();
    };

    assert_healthy_startup(196608, 8);
    for (case, leaf, has_intermediate, config, hostname) in [
        ("untrusted CA", "leaf.pem", true, &untrusted, "localhost"),
        ("wrong hostname", "leaf.pem", true, &trusted, "wrong.test"),
        (
            "missing intermediate",
            "leaf.pem",
            false,
            &trusted,
            "localhost",
        ),
        ("expired leaf", "expired.pem", true, &trusted, "localhost"),
    ] {
        certificates.install_chain(leaf, has_intermediate);
        server.0.reload_tls(false).unwrap();
        let before = driver.opened.lock().unwrap().len();
        let (mut connection, mut socket) = begin_tls(addr, config, hostname);
        assert_eq!(service.resource_counts().1, 1);
        let error = loop {
            assert!(connection.is_handshaking(), "{case}: handshake succeeded");
            match connection.complete_io(&mut socket) {
                Ok((read, written)) => assert_ne!((read, written), (0, 0), "{case}"),
                Err(error) => break error,
            }
        };
        let tls_error = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<rustls::Error>());
        assert!(
            matches!(
                (case, tls_error),
                (
                    "untrusted CA" | "missing intermediate",
                    Some(rustls::Error::InvalidCertificate(
                        CertificateError::UnknownIssuer
                    ))
                ) | (
                    "expired leaf",
                    Some(rustls::Error::InvalidCertificate(
                        CertificateError::Expired | CertificateError::ExpiredContext { .. }
                    ))
                ) | (
                    "wrong hostname",
                    Some(rustls::Error::InvalidCertificate(
                        CertificateError::NotValidForName
                            | CertificateError::NotValidForNameContext { .. }
                    ))
                )
            ),
            "{case}: unexpected certificate validation result: {error}"
        );
        match socket.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("{case}: expected the server to close the TCP stream, got {result:?}"),
        }
        wait_for_connection_cleanup();
        assert_eq!(driver.opened.lock().unwrap().len(), before, "{case}");
    }

    certificates.install_chain("leaf.pem", true);
    server.0.reload_tls(false).unwrap();
    assert_healthy_startup(196610, 36);
    server.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert!(TcpStream::connect(addr).is_err());

    let path = certificates.0.clone();
    drop(certificates);
    assert!(!path.exists(), "temporary TLS fixture was not removed");
}

#[test]
fn pg15_tls_deadline() {
    const BUDGET: Duration = Duration::from_millis(900);
    const TOLERANCE: Duration = Duration::from_millis(250);
    let certificates = CertificateDirectory::self_signed();
    let cert = certificates.0.join("cert.pem");
    let client = client_config(&cert);
    let tls = Server::new_test(
        listener_config(&cert, &certificates.0.join("key.pem")),
        Arc::new(ListenerDriver),
    )
    .sql_tls_config()
    .unwrap();
    let (driver, domain) = observed_runtime(BootstrapAuthMode::InsecureRootOnly);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let service = RunningPg(
        PgService::start_with_tls_deadline(
            listener,
            driver.clone(),
            domain,
            true,
            move || Some(tls.clone()),
            BUDGET,
        )
        .unwrap(),
    );
    assert_eq!(service.0.resource_counts(), (0, 0, 0));

    let assert_no_session = || {
        let deadline = Instant::now() + TOLERANCE;
        while service.0.resource_counts().1 != 0 {
            assert!(Instant::now() < deadline, "handshake socket not released");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(service.0.resource_counts().0, 0, "cancel registry");
        assert!(driver.opened.lock().unwrap().is_empty());
    };

    let mut hello = Vec::new();
    ClientConnection::new(client.clone(), ServerName::try_from("localhost").unwrap())
        .unwrap()
        .write_tls(&mut hello)
        .unwrap();
    let mut socket = connect(addr);
    let accepted = Instant::now();
    request_tls(&mut socket);
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut bytes_sent = 0;
    for byte in hello {
        match socket.write_all(&[byte]) {
            Ok(()) => bytes_sent += 1,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                ) =>
            {
                break;
            }
            Err(error) => panic!("writing a ClientHello byte failed: {error}"),
        }
        match socket.read(&mut [0]) {
            Ok(0) => break,
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => break,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            response => panic!("unexpected response during incomplete ClientHello: {response:?}"),
        }
        assert!(
            accepted.elapsed() < BUDGET + TOLERANCE,
            "ongoing ClientHello bytes kept the handshake open for {:?}",
            accepted.elapsed()
        );
    }
    let elapsed = accepted.elapsed();
    eprintln!("dripped ClientHello closed after {elapsed:?}, {bytes_sent} bytes sent");
    assert!(bytes_sent > 8);
    assert!((BUDGET - TOLERANCE..BUDGET + TOLERANCE).contains(&elapsed));
    assert_no_session();

    let mut socket = connect(addr);
    let accepted = Instant::now();
    socket.write_all(GSS_REQUEST_FRAME).unwrap();
    expect_negotiation_byte(&mut socket, b'N');
    socket
        .set_read_timeout(Some(Duration::from_millis(450)))
        .unwrap();
    let error = socket.read(&mut [0]).unwrap_err();
    assert!(matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ));
    request_tls(&mut socket);
    socket.write_all(b"\x16\x03\x01").unwrap();
    socket
        .set_read_timeout(Some(BUDGET - Duration::from_millis(200)))
        .unwrap();
    assert_tls_closed(&mut socket);
    let elapsed = accepted.elapsed();
    eprintln!("partial TLS record after GSS probe closed after {elapsed:?}");
    assert!((BUDGET - TOLERANCE..BUDGET + TOLERANCE).contains(&elapsed));
    assert_no_session();

    for (label, bytes, end_of_input) in [
        ("EOF during TLS record", &b"\x16\x03\x01"[..], true),
        (
            "peer fatal TLS alert",
            &b"\x15\x03\x03\x00\x02\x02\x28"[..],
            false,
        ),
    ] {
        let mut socket = connect(addr);
        request_tls(&mut socket);
        let started = Instant::now();
        socket.set_read_timeout(Some(BUDGET - TOLERANCE)).unwrap();
        socket.write_all(bytes).unwrap();
        if end_of_input {
            socket.shutdown(Shutdown::Write).unwrap();
        }
        assert_tls_closed(&mut socket);
        eprintln!("{label} closed after {:?}", started.elapsed());
        assert_no_session();
    }

    let mut stream = tls_connect(addr, &client);
    assert!(driver.opened.lock().unwrap().is_empty());
    stream
        .sock
        .set_read_timeout(Some(BUDGET + TOLERANCE))
        .unwrap();
    let error = stream.read(&mut [0]).unwrap_err();
    assert!(matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ));
    stream
        .sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(&startup(196610, "root")).unwrap();
    assert_eq!(receive(&mut stream), (b'R', vec![0; 4]));
    for _ in 0..6 {
        assert_eq!(receive(&mut stream).0, b'S');
    }
    let (tag, key) = receive(&mut stream);
    assert_eq!((tag, key.len()), (b'K', 36));
    assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
    assert!(matches!(&driver.opened.lock().unwrap()[..], [Some(_)]));
    assert_eq!(service.0.resource_counts().0, 1);
    send(&mut stream, b'Q', b"SELECT 1\0");
    assert_eq!(receive(&mut stream).0, b'T');
    assert_eq!(receive(&mut stream), (b'D', vec![0, 1, 0, 0, 0, 1, b'1']));
    assert_eq!(receive(&mut stream), (b'C', b"SELECT 1\0".to_vec()));
    assert_eq!(receive(&mut stream), (b'Z', b"I".to_vec()));
    send(&mut stream, b'X', b"");
    assert_tls_closed(&mut stream);
    service.0.close();
    assert_eq!(service.0.resource_counts(), (0, 0, 0));
    let path = certificates.0.clone();
    drop(certificates);
    assert!(!path.exists());
}

#[test]
fn pg15_tls_deadline_bounds_blocked_write() {
    const BUDGET: Duration = Duration::from_millis(200);
    const TOLERANCE: Duration = Duration::from_millis(250);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut sender = connect(addr);
    let (_unread_peer, _) = listener.accept().unwrap();
    let data = [0; 65536];
    sender.set_nonblocking(true).unwrap();
    let mut saturated = false;
    for _ in 0..1024 {
        match sender.write(&data) {
            Ok(n) => assert_ne!(n, 0),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                saturated = true;
                break;
            }
            Err(error) => panic!("filling the send buffer failed: {error}"),
        }
    }
    assert!(saturated, "TCP send buffer never filled");
    sender.set_nonblocking(false).unwrap();

    let started = Instant::now();
    let mut transport = PgDeadlineIo::new(sender, Some(started + BUDGET));
    let chunks = [IoSlice::new(&data), IoSlice::new(&data)];
    let error = loop {
        match transport.write_vectored(&chunks) {
            Ok(n) => {
                assert_ne!(n, 0);
                assert!(started.elapsed() < BUDGET + TOLERANCE);
            }
            Err(error) => break error,
        }
    };
    let elapsed = started.elapsed();
    eprintln!("blocked TLS socket write returned after {elapsed:?}");
    assert!(matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ));
    assert!((BUDGET - Duration::from_millis(50)..BUDGET + TOLERANCE).contains(&elapsed));
}
