// Copyright 2026 AsterSQL.
use crate::conn::{ConnResult, SessionDriver, TiDBContext, TlsState};
use crate::runtime::{BootstrapAuthMode, CanonicalConnectionDomain, ConcreteSessionDriver};
use crate::server::{Domain, Server, ServerConfig, ServerDriver, StatusConfig};
use astersql_parser_ast::SqlDialect;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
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
struct ObservedDriver {
    inner: ConcreteSessionDriver,
    opened: Mutex<Vec<Option<TlsState>>>,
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
        self.inner
            .open_ctx_with_dialect(id, capability, collation, database, tls, dialect)
    }
}

struct CertificateDirectory(PathBuf);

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
        std::fs::create_dir(&path).unwrap();
        let directory = Self(path);
        let output = Command::new("openssl")
            .current_dir(&directory.0)
            .args([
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
            ])
            .output()
            .expect("run openssl to generate the temporary TLS fixture");
        assert!(output.status.success(), "generate temporary TLS fixture");
        directory
    }
}

struct RunningServer(Arc<Server>);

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
    socket.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f").unwrap();
    let mut response = [0];
    socket.read_exact(&mut response).unwrap();
    assert_eq!(
        response,
        [b'S'],
        "configured PostgreSQL listener must accept SSLRequest"
    );
}

fn startup(version: u32, user: &str) -> Vec<u8> {
    let parameters = [b"user\0", user.as_bytes(), b"\0database\0test\0\0"].concat();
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

fn tls_connect(
    addr: SocketAddr,
    config: &Arc<ClientConfig>,
) -> StreamOwned<ClientConnection, TcpStream> {
    let mut socket = connect(addr);
    request_tls(&mut socket);
    let mut connection =
        ClientConnection::new(config.clone(), ServerName::try_from("localhost").unwrap()).unwrap();
    while connection.is_handshaking() {
        connection.complete_io(&mut socket).unwrap();
    }
    StreamOwned::new(connection, socket)
}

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

#[test]
fn pg15_tls_stream_startup_and_queries() {
    let certificates = CertificateDirectory::new();
    let cert = certificates.0.join("cert.pem");
    let key = certificates.0.join("key.pem");
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(&cert).unwrap())
        .unwrap();
    let client = Arc::new(
        ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let (domain, native) =
        astersql_session::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    native.execute("CREATE DATABASE test").unwrap();
    let driver = Arc::new(ObservedDriver {
        inner: ConcreteSessionDriver::new_for_test(
            domain.clone(),
            BootstrapAuthMode::InsecureRootOnly,
        ),
        opened: Mutex::new(Vec::new()),
    });
    let server = RunningServer(Server::new_test(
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
        },
        Arc::new(ListenerDriver),
    ));
    server
        .0
        .set_connection_runtime(
            driver.clone(),
            Arc::new(CanonicalConnectionDomain::new(domain)),
        )
        .unwrap();
    server.0.run(Arc::new(ListenerDriver)).unwrap();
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
    assert_error(&mut invalid, b"C28P01");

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
