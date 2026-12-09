// Copyright 2026 AsterSQL.
//! Real external libpq client regression. Install libpq 18 and Python 3;
//! PG_LIBPQ_LIBRARY selects the system library. No protocol code is reimplemented.
use crate::pg_tls_test::{
    CertificateDirectory, ObservedConnectionDomain, ObservedDriver, RunningServer,
};
use crate::runtime::{BootstrapAuthMode, CanonicalConnectionDomain, ConcreteSessionDriver};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn postgres_client_protocol_versions() {
    pg_introspection_clients();
}

#[test]
fn pg_introspection_clients() {
    run_clients(true);
}

#[test]
fn pg_introspection_clients_mysql_only() {
    run_clients(false);
}

const SCRAM_READER: &str = "scram_reader";
const SCRAM_DATABASE: &str = "scram_libpq";
const SECURITY_PROBE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg_security_libpq.py");

struct ScramFixture {
    server: RunningServer,
    driver: Arc<ObservedDriver>,
    ids: Arc<ObservedConnectionDomain>,
    certificates: CertificateDirectory,
}

fn scram_fixture(mysql_probe: bool, verifier: Option<&str>) -> ScramFixture {
    use crate::pg_tls_test::{listener_config, start_server_with_runtime};
    use astersql_parser_ast::SqlDialect;
    use astersql_session::runtime::{
        ConcreteSession, CreateAnalyzeSession, PgDatabaseCommand, PgSchemaCommand,
    };

    let (kernel, native) = CreateAnalyzeSession().unwrap();
    if let Some(verifier) = verifier {
        assert!(
            verifier
                .bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || b"-:$+/=".contains(&byte) }),
            "unexpected character in generated verifier"
        );
        let sql = format!(
            "CREATE USER '{SCRAM_READER}'@'%' IDENTIFIED WITH 'postgresql_scram_sha256' AS '{verifier}' REQUIRE SSL"
        );
        assert!(
            native.execute(&sql).is_ok(),
            "shared SCRAM account import failed"
        );
    } else {
        crate::pg_conn_test::import_scram_user(&native, SCRAM_READER);
    }
    if mysql_probe {
        native
            .execute("CREATE TABLE test.scram_mysql_probe (id INT)")
            .unwrap();
        native
            .execute("INSERT INTO test.scram_mysql_probe VALUES (31)")
            .unwrap();
    }
    let mut owner = ConcreteSession::new_with_dialect(kernel.clone(), SqlDialect::PostgreSQL);
    owner.SetAuthenticatedUser("root".into(), true);
    owner.execute("CREATE DATABASE scram_libpq").unwrap();
    owner.execute("USE scram_libpq").unwrap();
    owner
        .pg_schema_command(&PgSchemaCommand::Owner {
            schema: "public".into(),
            owner: "root".into(),
        })
        .unwrap();
    owner
        .execute("CREATE TABLE auth_probe (id integer)")
        .unwrap();
    owner.execute("INSERT INTO auth_probe VALUES (1)").unwrap();
    for (role, public, grant) in [("PUBLIC", true, false), (SCRAM_READER, false, true)] {
        owner
            .pg_database_facts(Some(&PgDatabaseCommand::Privileges {
                database: SCRAM_DATABASE.into(),
                role: role.into(),
                public,
                privileges: "CONNECT".into(),
                grant,
                grant_option: false,
                cascade: false,
            }))
            .unwrap();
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
    }
    owner
        .pg_schema_privilege_command(&PgSchemaCommand::TablePrivileges {
            sequence: false,
            columns: Vec::new(),
            schema: Some("public".into()),
            table: "auth_probe".into(),
            grantee: SCRAM_READER.into(),
            public: false,
            privileges: "SELECT".into(),
            grant: true,
            grant_option: false,
            cascade: false,
        })
        .unwrap();

    let certificates = CertificateDirectory::ca_chain();
    certificates.install_chain("leaf.pem", true);
    let config = listener_config(
        &certificates.0.join("chain.pem"),
        &certificates.0.join("leaf.key"),
    );
    // The bootstrap exception is for the fixture's MySQL root only. The
    // non-root PG account uses the normal shared SCRAM path and requires TLS.
    let driver = Arc::new(ObservedDriver::new(
        ConcreteSessionDriver::from_initialized_domain(
            kernel.clone(),
            BootstrapAuthMode::InsecureRootOnly,
        ),
    ));
    let ids = Arc::new(ObservedConnectionDomain::new(Arc::new(
        CanonicalConnectionDomain::new(kernel),
    )));
    let server = start_server_with_runtime(config, driver.clone(), ids.clone());
    ScramFixture {
        server,
        driver,
        ids,
        certificates,
    }
}

fn security_probe() -> Command {
    let mut command = Command::new("python3");
    command.args(["-E", SECURITY_PROBE]).env("LC_ALL", "C");
    command
}

#[test]
fn pg15_libpq_scram() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    use std::time::Instant;

    let ScramFixture {
        server,
        driver,
        ids,
        certificates,
    } = scram_fixture(true, None);
    let pg = server.0.postgres_listener_addr().unwrap();
    let mysql_addr = server.0.listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let read_mysql = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, "SELECT id FROM test.scram_mysql_probe"),
            vec![vec![Some(b"31".to_vec())]],
        );
    };
    read_mysql(&mut mysql);
    assert_eq!(ids.allocated_count(), 1);

    struct Probe(Child);
    impl Drop for Probe {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    let mut opened = 0;
    for protocol in ["3.0", "3.2"] {
        for case in ["success", "wrong-password", "binding-required", "recovery"] {
            let mut probe = Probe(
                security_probe()
                    .args(["scram", "target", protocol, case])
                    .arg(pg.port().to_string())
                    .arg(certificates.0.join("root.pem"))
                    .args([SCRAM_READER, SCRAM_DATABASE])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("start independent libpq probe"),
            );
            let mut output = BufReader::new(probe.0.stdout.take().unwrap());
            let mut evidence = String::new();
            output.read_line(&mut evidence).unwrap();
            assert!(
                evidence.starts_with("libpq "),
                "protocol {protocol}, {case}: probe did not reach its checkpoint"
            );
            if matches!(case, "success" | "recovery") {
                assert_eq!(service.resource_counts().0, 1);
                assert_eq!(
                    driver.latest_context().user_identity().unwrap(),
                    "scram_reader@%"
                );
            }
            read_mysql(&mut mysql);
            drop(probe.0.stdin.take());
            assert!(probe.0.wait().unwrap().success(), "libpq probe failed");
            opened += 1;
            let deadline = Instant::now() + Duration::from_secs(5);
            while service.resource_counts() != (0, 0, 0)
                || ids.allocated_count() != 1
                || driver.session_counts().2 != 0
            {
                assert!(
                    Instant::now() < deadline,
                    "PG resources did not return to baseline"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(driver.session_counts(), (opened, opened, 0));
            println!("{}", evidence.trim_end());
        }
    }
    read_mysql(&mut mysql);
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    server.0.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
    assert_eq!(ids.allocated_count(), 0);
    for addr in [pg, mysql_addr] {
        assert!(TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_err());
    }
    println!(
        "same MySQL connection read 31 before, during and after PG; active/socket/worker=(0,0,0), IDs=1 between probes, 0 after shutdown"
    );
    let certificate_path = certificates.0.clone();
    drop(certificates);
    assert!(!certificate_path.exists());

    assert!(
        security_probe()
            .args(["scram", "reference"])
            .status()
            .expect("start PostgreSQL 18.6 reference probe")
            .success(),
        "PostgreSQL 18.6 reference probe failed"
    );
}

#[derive(Clone, Copy)]
enum SignatureCase {
    WrongValue,
    WrongLength,
    InvalidBase64,
    Recovery,
}

pub(crate) struct ScramSignatureProbe {
    case: SignatureCase,
    finals: usize,
    queries: Vec<u8>,
}

impl ScramSignatureProbe {
    pub(crate) fn final_message(&mut self, message: String) -> String {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        self.finals += 1;
        match self.case {
            SignatureCase::WrongValue => {
                let mut signature = STANDARD
                    .decode(message.strip_prefix("v=").expect("SCRAM final verifier"))
                    .expect("generated verifier is Base64");
                assert_eq!(signature.len(), 32);
                signature[0] ^= 1;
                format!("v={}", STANDARD.encode(signature))
            }
            SignatureCase::WrongLength => "v=AA==".into(),
            SignatureCase::InvalidBase64 => "v=!!!!".into(),
            SignatureCase::Recovery => message,
        }
    }

    pub(crate) fn frontend_message(&mut self, tag: u8) {
        if matches!(tag, b'Q' | b'P' | b'B' | b'E') {
            self.queries.push(tag);
        }
    }
}

#[test]
fn pg15_libpq_server_signature() {
    use SignatureCase::*;
    use std::time::Instant;

    let ScramFixture {
        server,
        driver,
        ids,
        certificates,
    } = scram_fixture(false, None);
    let pg = server.0.postgres_listener_addr().unwrap();
    let service = server.0.postgres_service_for_test();
    let baseline = (0, 0, 0);
    assert_eq!(service.resource_counts(), baseline);
    assert_eq!(ids.allocated_count(), 0);
    assert_eq!(driver.session_counts(), baseline);

    let mut opened = 0;
    for protocol in ["3.0", "3.2"] {
        for (case, name) in [
            (WrongValue, "wrong-value"),
            (WrongLength, "wrong-length"),
            (InvalidBase64, "invalid-base64"),
            (Recovery, "recovery"),
        ] {
            assert!(
                service
                    .scram_signature_probe
                    .lock()
                    .unwrap()
                    .replace(ScramSignatureProbe {
                        case,
                        finals: 0,
                        queries: Vec::new(),
                    })
                    .is_none()
            );
            let output = security_probe()
                .args(["signature", protocol, name])
                .arg(pg.port().to_string())
                .arg(certificates.0.join("root.pem"))
                .args([SCRAM_READER, SCRAM_DATABASE])
                .output()
                .expect("start independent libpq signature probe");
            assert!(
                output.status.success(),
                "protocol {protocol} {name}: {}",
                String::from_utf8_lossy(&output.stderr).trim(),
            );
            let evidence = String::from_utf8(output.stdout).unwrap();
            assert!(evidence.starts_with("libpq "));

            // Wait for the server to read through client shutdown before checking for SQL.
            opened += 1;
            let deadline = Instant::now() + Duration::from_secs(5);
            while service.resource_counts() != baseline || ids.allocated_count() != 0 {
                assert!(
                    Instant::now() < deadline,
                    "protocol {protocol} {name}: PG resource leak"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(driver.session_counts(), (opened, opened, 0));
            let observation = service
                .scram_signature_probe
                .lock()
                .unwrap()
                .take()
                .unwrap();
            assert_eq!(observation.finals, 1, "protocol {protocol} {name}");
            let (expected, received): (&[u8], _) = if matches!(case, Recovery) {
                (b"QQ", "Query, Query")
            } else {
                (b"", "no Query, Parse, Bind or Execute")
            };
            assert_eq!(observation.queries, expected, "protocol {protocol} {name}");
            println!(
                "{}; server received: {received}; active/socket/worker {baseline:?} -> {:?}",
                evidence.trim_end(),
                service.resource_counts(),
            );
        }
    }
    server.0.close();
    assert!(TcpStream::connect_timeout(&pg, Duration::from_secs(1)).is_err());
    let certificate_path = certificates.0.clone();
    drop(certificates);
    assert!(!certificate_path.exists());
}

#[test]
fn pg15_scram_password_bytes() {
    use std::time::Instant;

    for input in [
        "ascii",
        "saslprep-mapping",
        "saslprep-prohibited",
        "invalid-utf8",
    ] {
        let derived = security_probe()
            .args(["password-bytes", "derive", input, SCRAM_READER])
            .output()
            .expect("start independent libpq verifier derivation");
        assert!(
            derived.status.success(),
            "{input}: verifier derivation or independent key check failed: {}",
            String::from_utf8_lossy(&derived.stderr).trim()
        );
        let verifier = std::str::from_utf8(&derived.stdout).expect("verifier must be ASCII");
        let ScramFixture {
            server,
            driver,
            ids,
            certificates,
        } = scram_fixture(false, Some(verifier));
        let pg = server.0.postgres_listener_addr().unwrap();
        let service = server.0.postgres_service_for_test();
        let baseline = (0, 0, 0);
        assert_eq!(service.resource_counts(), baseline);
        assert_eq!(driver.session_counts(), baseline);
        assert_eq!(ids.allocated_count(), 0);

        let mut opened = 0;
        for protocol in ["3.0", "3.2"] {
            for case in ["success", "wrong-password", "recovery"] {
                let output = security_probe()
                    .args([
                        "password-bytes",
                        "login",
                        input,
                        SCRAM_READER,
                        protocol,
                        case,
                    ])
                    .arg(pg.port().to_string())
                    .arg(certificates.0.join("root.pem"))
                    .arg(SCRAM_DATABASE)
                    .output()
                    .expect("start independent libpq password byte probe");
                assert!(
                    output.status.success(),
                    "{input} protocol {protocol} {case}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                let evidence = std::str::from_utf8(&output.stdout).unwrap();
                assert!(evidence.starts_with("libpq "));
                opened += 1;
                let deadline = Instant::now() + Duration::from_secs(5);
                while service.resource_counts() != baseline
                    || driver.session_counts() != (opened, opened, 0)
                    || ids.allocated_count() != 0
                {
                    assert!(
                        Instant::now() < deadline,
                        "{input} protocol {protocol} {case}: PG resources did not return to baseline"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                println!(
                    "{}; active/socket/worker={baseline:?}, IDs=0",
                    evidence.trim_end()
                );
            }
        }
        server.0.close();
        assert!(TcpStream::connect_timeout(&pg, Duration::from_secs(1)).is_err());
        let certificate_path = certificates.0.clone();
        drop(certificates);
        assert!(!certificate_path.exists());
    }
}

#[test]
fn pg15_libpq_tls() {
    use crate::pg_tls_test::{
        CertificateDirectory, ObservedConnectionDomain, ObservedDriver, listener_config,
        start_server_with_runtime,
    };
    use std::time::Instant;

    let certificates = CertificateDirectory::ca_chain();
    let chain = certificates.0.join("chain.pem");
    let key = certificates.0.join("leaf.key");
    certificates.install_chain("leaf.pem", true);

    // MySQL applies the shared account quota after its handshake reply.
    let (kernel, native) =
        astersql_session::runtime::CreateUnbootstrappedRootSessionForTest().unwrap();
    native
        .execute("CREATE DATABASE IF NOT EXISTS test")
        .unwrap();
    drop(native);
    let driver = Arc::new(ObservedDriver::new(ConcreteSessionDriver::new_for_test(
        kernel.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    )));
    let domain = Arc::new(ObservedConnectionDomain::new(Arc::new(
        CanonicalConnectionDomain::new(kernel),
    )));
    let config = listener_config(&chain, &key);
    let tls = start_server_with_runtime(config.clone(), driver.clone(), domain.clone());
    let mut plain_config = config;
    plain_config.sql_tls_certificate = None;
    plain_config.sql_tls_key = None;
    let plain = start_server_with_runtime(plain_config, driver.clone(), domain.clone());
    let tls_service = tls.0.postgres_service_for_test();
    let plain_service = plain.0.postgres_service_for_test();
    let tls_addr = tls.0.postgres_listener_addr().unwrap();
    let plain_addr = plain.0.postgres_listener_addr().unwrap();
    assert_eq!(tls_service.resource_counts(), (0, 0, 0));
    assert_eq!(plain_service.resource_counts(), (0, 0, 0));
    assert_eq!(domain.allocated_count(), 0);
    assert_eq!(driver.session_counts(), (0, 0, 0));

    let mysql_addr = tls.0.listener_addr().unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let ping_mysql = |mysql: &mut TcpStream| {
        mysql_packet(mysql, 0, &[0x0e]); // COM_PING
        assert_eq!(mysql_read(mysql).first(), Some(&0));
    };
    ping_mysql(&mut mysql);
    let mysql_ids = domain.allocated_count();
    assert_eq!(mysql_ids, 1);

    let assert_idle = |case| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (tls_active, tls_sockets, _) = tls_service.resource_counts();
            let (plain_active, plain_sockets, _) = plain_service.resource_counts();
            let ids = domain.allocated_count();
            let contexts = driver.session_counts().2;
            if (tls_active, tls_sockets, plain_active, plain_sockets) == (0, 0, 0, 0)
                && ids == mysql_ids
                && contexts == 0
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{case}: PG connection cleanup timed out, TLS active/socket={tls_active}/{tls_sockets}, plain active/socket={plain_active}/{plain_sockets}, ids={ids}, contexts={contexts}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    for protocol in ["3.0", "3.2"] {
        let probe = |case| {
            let before = driver.session_counts();
            let output = Command::new("python3")
                .arg("-E")
                .env("LC_ALL", "C")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/testdata/pg_security_libpq.py"
                ))
                .args(["tls", protocol, case])
                .arg(tls_addr.port().to_string())
                .arg(plain_addr.port().to_string())
                .arg(&certificates.0)
                .output()
                .expect("run the independent libpq TLS probe");
            assert!(
                output.status.success(),
                "protocol {protocol}, {case}: libpq probe failed ({})\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_idle(case);
            let opened = usize::from(case == "trusted");
            assert_eq!(
                driver.session_counts(),
                (before.0 + opened, before.1 + opened, 0),
                "protocol {protocol}, {case}: PG session handoff"
            );
            println!("{}", String::from_utf8_lossy(&output.stdout).trim_end());
        };

        probe("trusted");
        for (case, leaf, include_intermediate) in [
            ("untrusted-ca", "leaf.pem", true),
            ("wrong-hostname", "leaf.pem", true),
            ("missing-intermediate", "leaf.pem", false),
            ("expired-leaf", "expired.pem", true),
        ] {
            certificates.install_chain(leaf, include_intermediate);
            tls.0.reload_tls(false).unwrap();
            probe(case);
            certificates.install_chain("leaf.pem", true);
            tls.0.reload_tls(false).unwrap();
            probe("trusted");
        }
        for case in ["refuse-require", "refuse-verify-full"] {
            probe(case);
            probe("trusted");
        }
        ping_mysql(&mut mysql);
    }

    mysql_packet(&mut mysql, 0, &[0x01]); // COM_QUIT
    drop(mysql);
    tls.0.close();
    plain.0.close();
    assert_eq!(tls_service.resource_counts(), (0, 0, 0));
    assert_eq!(plain_service.resource_counts(), (0, 0, 0));
    assert_eq!(domain.allocated_count(), 0);
    assert_eq!(driver.session_counts(), (14, 14, 0));
    for address in [tls_addr, plain_addr, mysql_addr] {
        assert!(TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_err());
    }
    let path = certificates.0.clone();
    drop(certificates);
    assert!(!path.exists(), "temporary TLS fixture was not removed");
}

#[test]
fn pg_introspection_clients_stored_view_source() {
    for (stored, expected) in [
        (
            "CREATE VIEW `as` AS SELECT 'AS WITH LOCAL CHECK OPTION' AS label",
            "SELECT 'AS WITH LOCAL CHECK OPTION' AS label",
        ),
        (
            "CREATE VIEW v AS SELECT id FROM t WITH LOCAL CHECK OPTION;",
            "SELECT id FROM t",
        ),
        (
            "CREATE VIEW v AS SELECT id FROM t WITH CASCADED CHECK OPTION",
            "SELECT id FROM t",
        ),
        (
            "CREATE VIEW v AS /* AS ignored */ SELECT 1",
            "/* AS ignored */ SELECT 1",
        ),
        ("SELECT 1", "SELECT 1"),
        ("SELECT 1 UNION ALL SELECT 2", "SELECT 1 UNION ALL SELECT 2"),
        (
            "CREATE VIEW v (`AS`) /* AS ignored */ AS SELECT 'AS' WITH CHECK OPTION;",
            "SELECT 'AS'",
        ),
    ] {
        assert_eq!(
            crate::pg_name::stored_view_select(stored).unwrap(),
            expected
        );
    }
    assert!(crate::pg_name::stored_view_select("DROP TABLE t").is_err());
    assert!(crate::pg_name::stored_view_select("SELECT 1; SELECT 2").is_err());
}

struct CloseServer<'a>(&'a crate::server::Server);

impl Drop for CloseServer<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[test]
fn cat14_50() {
    const BOOT: &str = "cat14_50_boot";
    const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cat14_50/libpq.py");
    assert!(
        std::env::var_os("PG_LIBPQ_LIBRARY").is_some(),
        "PG_LIBPQ_LIBRARY must select a real libpq 18 build"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();

    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let _cleanup = Cleanup(|| {
        server.close();
        let results = [
            "DROP DATABASE IF EXISTS cli_catalog",
            "DROP DATABASE IF EXISTS cat14_50_boot",
            "DROP USER IF EXISTS 'cat14_50_reader'@'%'",
            "DROP USER IF EXISTS 'cat14_50_owner'@'%'",
        ]
        .map(|sql| native.execute(sql));
        domain.close();
        if !std::thread::panicking() {
            for result in results {
                result.unwrap();
            }
            assert!(TcpStream::connect(pg).is_err());
            assert!(TcpStream::connect(mysql).is_err());
        }
    });

    native.execute("CREATE DATABASE cat14_50_boot").unwrap();
    let run_libpq = |phase| {
        let result = Command::new("python3")
            .arg(SCRIPT)
            .args([
                "aster",
                phase,
                "127.0.0.1",
                &pg.port().to_string(),
                BOOT,
                "root",
            ])
            .output()
            .expect("Python 3 is required to call the external libpq client");
        println!(
            "cat14_50 libpq {phase} exit={:?}\n{}",
            result.status.code(),
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    run_libpq("setup");
    // The PG owner still uses the native planner for table DDL and INSERT.
    native
        .execute("GRANT CREATE,DROP,INSERT,SELECT ON cli_catalog.* TO 'cat14_50_owner'@'%'")
        .unwrap();

    let mut socket = TcpStream::connect(mysql).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql_handshake(&mut socket);
    mysql_query(
        &mut socket,
        "CREATE TABLE cat14_50_boot.mysql_probe (id INT)",
    );
    mysql_query(
        &mut socket,
        "INSERT INTO cat14_50_boot.mysql_probe VALUES (50)",
    );
    let mysql_probe = |socket: &mut TcpStream, phase| {
        let sql = "SELECT id FROM cat14_50_boot.mysql_probe";
        let rows = mysql_query(socket, sql);
        println!("cat14_50 MySQL {phase} sql={sql} rows={rows:?}");
        assert_eq!(rows, vec![vec![Some(b"50".to_vec())]]);
    };
    mysql_probe(&mut socket, "before");
    run_libpq("workflow");
    mysql_probe(&mut socket, "after");
    mysql_packet(&mut socket, 0, &[0x0e]); // COM_PING
    assert_eq!(mysql_read(&mut socket).first(), Some(&0));
    mysql_packet(&mut socket, 0, &[0x01]); // COM_QUIT
}

#[test]
fn cat14_51() {
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    native.execute("CREATE DATABASE cat14_51_boot").unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                native
                    .execute(
                        "GRANT CREATE,ALTER,DROP,SELECT ON cli_catalog.* TO 'cat14_51_owner'@'%'",
                    )
                    .unwrap();
            }
            let output = Command::new("python3")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/testdata/cat14_51/psql.py"
                ))
                .args([
                    "127.0.0.1",
                    &address.port().to_string(),
                    "cat14_51_boot",
                    "root",
                    "0",
                ])
                .env("CAT14_51_PHASE", phase)
                .output()
                .unwrap();
            println!(
                "cat14_51 {phase} exit={:?}\n{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cli_catalog",
        "DROP DATABASE IF EXISTS cat14_51_boot",
        "DROP USER IF EXISTS 'cat14_51_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    if let Err(error) = result {
        for error in cleanup.into_iter().filter_map(Result::err) {
            eprintln!("cat14_51 cleanup: {error}");
        }
        std::panic::resume_unwind(error);
    }
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn cat14_53() {
    const BOOT: &str = "cat14_53_boot";
    const SOURCE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_53/JdbcCatalog.java"
    );
    let library = std::env::var_os("PG_JDBC_42_7_8")
        .map(std::path::PathBuf::from)
        .expect("PG_JDBC_42_7_8 must point to the official PostgreSQL JDBC 42.7.8 JAR");
    assert!(library.is_file(), "missing PostgreSQL JDBC 42.7.8 JAR");
    let java = std::env::var_os("PG_JAVA").unwrap_or_else(|| "java".into());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_53_boot").unwrap();
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                // The native planner also checks the owner's backing DDL grants.
                native.execute("GRANT CREATE,DROP,ALTER,SELECT,CREATE VIEW ON cat14_53_catalog.* TO 'cat14_53_owner'@'%'").unwrap();
            }
            let output = jdbc_source_command(&java, &library, std::path::Path::new(SOURCE))
                .args(["127.0.0.1", &address.port().to_string(), BOOT, phase])
                .output()
                .expect("Java 17 or newer is required for the JDBC catalog regression");
            let stdout = String::from_utf8(output.stdout).expect("JDBC UTF-8 evidence");
            if std::env::var_os("CAT14_53_TRACE").is_some() || !output.status.success() {
                println!("{stdout}");
            }
            assert!(
                output.status.success(),
                "JDBC {phase} exit={:?}
{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            if phase == "workflow" {
                let actual = stdout
                    .lines()
                    .filter_map(|line| line.strip_prefix("EVIDENCE "));
                let expected = include_str!("testdata/cat14_53/postgresql18.snapshot").lines();
                let mut actual = actual.enumerate();
                for line in expected {
                    let (number, got) = actual.next().expect("JDBC evidence ended early");
                    assert_eq!(got, line, "JDBC evidence line {}", number + 1);
                }
                assert!(actual.next().is_none(), "unexpected trailing JDBC evidence");
                println!("JDBC catalog matrix and field descriptions match PostgreSQL");
            }
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_53_catalog",
        "DROP DATABASE IF EXISTS cat14_53_boot",
        "DROP USER IF EXISTS 'cat14_53_none'@'%'",
        "DROP USER IF EXISTS 'cat14_53_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_53_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn cat14_62() {
    const BOOT: &str = "cat14_62_boot";
    const WORKFLOW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cat14_62/workflow.py");
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let port = address.port().to_string();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_62_boot").unwrap();
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                native
                    .execute("GRANT CREATE,DROP,ALTER,INSERT,SELECT ON cat14_62.* TO 'cat14_62_owner'@'%'")
                    .unwrap();
            }
            let output = Command::new("python3")
                .arg(WORKFLOW)
                .args(["127.0.0.1", &port, BOOT, phase])
                .output()
                .unwrap();
            println!("{}", String::from_utf8_lossy(&output.stdout));
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_62",
        "DROP DATABASE IF EXISTS cat14_62_boot",
        "DROP USER IF EXISTS 'cat14_62_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_62_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    if let Err(error) = result {
        for error in cleanup.into_iter().filter_map(Result::err) {
            eprintln!("cat14_62 cleanup: {error}");
        }
        std::panic::resume_unwind(error);
    }
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn cat14_54() {
    const BOOT: &str = "cat14_54_boot";
    const SOURCE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_54/JdbcColumns.java"
    );
    let library = std::env::var_os("PG_JDBC_42_7_8")
        .map(std::path::PathBuf::from)
        .expect("PG_JDBC_42_7_8 must point to the official PostgreSQL JDBC 42.7.8 JAR");
    assert!(library.is_file(), "missing PostgreSQL JDBC 42.7.8 JAR");
    let java = std::env::var_os("PG_JAVA").unwrap_or_else(|| "java".into());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_54_boot").unwrap();
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                // The native planner also checks the owner's backing DDL grants.
                native.execute("GRANT CREATE,DROP,ALTER,SELECT ON cat14_54_catalog.* TO 'cat14_54_owner'@'%'").unwrap();
            }
            let output = jdbc_source_command(&java, &library, std::path::Path::new(SOURCE))
                .args(["127.0.0.1", &address.port().to_string(), BOOT, phase])
                .output()
                .expect("Java 17 or newer is required for the JDBC catalog regression");
            let stdout = String::from_utf8(output.stdout).expect("JDBC UTF-8 evidence");
            if std::env::var_os("CAT14_54_TRACE").is_some() || !output.status.success() {
                println!("{stdout}");
            }
            assert!(
                output.status.success(),
                "JDBC {phase} exit={:?}
{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            if phase == "workflow" {
                let actual = stdout
                    .lines()
                    .filter_map(|line| line.strip_prefix("EVIDENCE "));
                let expected = include_str!("testdata/cat14_54/postgresql18.snapshot").lines();
                let mut actual = actual.enumerate();
                for line in expected {
                    let (number, got) = actual.next().expect("JDBC evidence ended early");
                    assert_eq!(got, line, "JDBC evidence line {}", number + 1);
                }
                assert!(actual.next().is_none(), "unexpected trailing JDBC evidence");
                println!("JDBC column values and descriptions match PostgreSQL");
            }
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_54_catalog",
        "DROP DATABASE IF EXISTS cat14_54_boot",
        "DROP USER IF EXISTS 'cat14_54_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_54_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn cat14_55() {
    const BOOT: &str = "cat14_55_boot";
    const SOURCE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_55/JdbcKeys.java"
    );
    let library = std::env::var_os("PG_JDBC_42_7_8")
        .map(std::path::PathBuf::from)
        .expect("PG_JDBC_42_7_8 must point to the official PostgreSQL JDBC 42.7.8 JAR");
    assert!(library.is_file(), "missing PostgreSQL JDBC 42.7.8 JAR");
    let java = std::env::var_os("PG_JAVA").unwrap_or_else(|| "java".into());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_55_boot").unwrap();
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                // The native planner also checks the owner's backing DDL grants.
                native.execute("GRANT CREATE,DROP,ALTER,SELECT,REFERENCES,INDEX ON cat14_55_catalog.* TO 'cat14_55_owner'@'%'").unwrap();
            }
            let output = jdbc_source_command(&java, &library, std::path::Path::new(SOURCE))
                .args(["127.0.0.1", &address.port().to_string(), BOOT, phase])
                .output()
                .expect("Java 17 or newer is required for the JDBC catalog regression");
            let stdout = String::from_utf8(output.stdout).expect("JDBC UTF-8 evidence");
            if std::env::var_os("CAT14_55_TRACE").is_some() || !output.status.success() {
                println!("{stdout}");
            }
            assert!(
                output.status.success(),
                "JDBC {phase} exit={:?}
{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            if phase == "workflow" {
                let actual = stdout
                    .lines()
                    .filter_map(|line| line.strip_prefix("EVIDENCE "));
                let expected = include_str!("testdata/cat14_55/postgresql18.snapshot").lines();
                let mut actual = actual.enumerate();
                for line in expected {
                    let (number, got) = actual.next().expect("JDBC evidence ended early");
                    assert_eq!(got, line, "JDBC evidence line {}", number + 1);
                }
                assert!(actual.next().is_none(), "unexpected trailing JDBC evidence");
                println!("JDBC key values and descriptions verified");
            }
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_55_catalog",
        "DROP DATABASE IF EXISTS cat14_55_boot",
        "DROP USER IF EXISTS 'cat14_55_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_55_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn cat14_56() {
    const BOOT: &str = "cat14_56_boot";
    const SOURCE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_56/JdbcIndexes.java"
    );
    let library = std::env::var_os("PG_JDBC_42_7_8")
        .map(std::path::PathBuf::from)
        .expect("PG_JDBC_42_7_8 must point to the official PostgreSQL JDBC 42.7.8 JAR");
    assert!(library.is_file(), "missing PostgreSQL JDBC 42.7.8 JAR");
    let java = std::env::var_os("PG_JAVA").unwrap_or_else(|| "java".into());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_56_boot").unwrap();
        for phase in ["setup", "before", "after"] {
            if phase == "before" {
                // The native planner also checks the owner's backing DDL grants.
                native.execute("GRANT CREATE,DROP,ALTER,SELECT,REFERENCES,INDEX ON cat14_56_catalog.* TO 'cat14_56_owner'@'%'").unwrap();
            }
            if phase == "after" {
                native
                    .execute("ANALYZE TABLE cat14_56_catalog.jdbc_probe")
                    .unwrap();
            }
            let output = jdbc_source_command(&java, &library, std::path::Path::new(SOURCE))
                .args(["127.0.0.1", &address.port().to_string(), BOOT, phase])
                .output()
                .expect("Java 17 or newer is required for the JDBC catalog regression");
            let stdout = String::from_utf8(output.stdout).expect("JDBC UTF-8 evidence");
            if std::env::var_os("CAT14_56_TRACE").is_some() || !output.status.success() {
                println!("{stdout}");
            }
            assert!(
                output.status.success(),
                "JDBC {phase} exit={:?}
{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_56_catalog",
        "DROP DATABASE IF EXISTS cat14_56_boot",
        "DROP USER IF EXISTS 'cat14_56_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_56_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn cat14_57() {
    const BOOT: &str = "cat14_57_boot";
    const SOURCE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_57/TypeProbe.java"
    );
    let library = std::env::var_os("PG_JDBC_42_7_8")
        .map(std::path::PathBuf::from)
        .expect("PG_JDBC_42_7_8 must point to the official PostgreSQL JDBC 42.7.8 JAR");
    assert!(library.is_file(), "missing PostgreSQL JDBC 42.7.8 JAR");
    let java = std::env::var_os("PG_JAVA").unwrap_or_else(|| "java".into());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_57_boot").unwrap();
        for phase in ["setup", "workflow"] {
            let output = jdbc_source_command(&java, &library, std::path::Path::new(SOURCE))
                .args(["127.0.0.1", &address.port().to_string(), BOOT, phase])
                .output()
                .expect("Java 17 or newer is required for the JDBC catalog regression");
            let stdout = String::from_utf8(output.stdout).expect("JDBC UTF-8 evidence");
            if std::env::var_os("CAT14_57_TRACE").is_some() || !output.status.success() {
                println!("{stdout}");
            }
            assert!(
                output.status.success(),
                "JDBC {phase} exit={:?}
{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        crate::pg_catalog_test::jdbc_type_input_wire(address);
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_57_catalog",
        "DROP DATABASE IF EXISTS cat14_57_boot",
        "DROP USER IF EXISTS 'cat14_57_reader'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn cat14_52() {
    const BOOT: &str = "cat14_52_boot";
    const SCRIPT: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_52/privilege.py"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_52_boot").unwrap();
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                // Table creation and fixture INSERT still use the native planner.
                native
                    .execute(
                        "GRANT CREATE,DROP,INSERT ON cat14_52_catalog.* TO 'cat14_52_owner'@'%'",
                    )
                    .unwrap();
            }
            let output = Command::new("python3")
                .arg(SCRIPT)
                .args(["127.0.0.1", &address.port().to_string(), BOOT, phase])
                .output()
                .expect("Python 3 is required to run psql and libpq");
            println!(
                "cat14_52 {phase} exit={:?}\n{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_52_catalog",
        "DROP DATABASE IF EXISTS cat14_52_boot",
        "DROP USER IF EXISTS 'cat14_52_none'@'%'",
        "DROP USER IF EXISTS 'cat14_52_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_52_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    if let Err(error) = result {
        for error in cleanup.into_iter().filter_map(Result::err) {
            eprintln!("cat14_52 cleanup: {error}");
        }
        std::panic::resume_unwind(error);
    }
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn cat14_58() {
    const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cat14_58/replay.py");
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let port = address.port().to_string();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_58_boot").unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("python3")
                .arg(SCRIPT)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "cat14_58 {args:?} failed: {status}");
        };
        run(&["127.0.0.1", &port, "cat14_58_boot", "setup"]);
        native
            .execute(
                "GRANT CREATE, DROP, INSERT, SELECT ON cat14_58_capture.* TO 'cat14_58_owner'@'%'",
            )
            .unwrap();
        run(&["127.0.0.1", &port, "cat14_58_boot", "workflow"]);
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_58_capture",
        "DROP DATABASE IF EXISTS cat14_58_boot",
        "DROP USER IF EXISTS 'cat14_58_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_58_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    if let Err(error) = result {
        for error in cleanup.into_iter().filter_map(Result::err) {
            eprintln!("cat14_58 cleanup: {error}");
        }
        std::panic::resume_unwind(error);
    }
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
}

// Explicit modes keep ordinary unit runs from starting external services.
#[test]
fn cat14_59_realtikv() {
    let Ok(mode) = std::env::var("PG59_MODE") else {
        return;
    };
    if mode == "schedule" {
        let status = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/cat14_59/realtikv.py"
            ))
            .env("PG59_TEST_BINARY", std::env::current_exe().unwrap())
            .status()
            .unwrap();
        assert!(status.success(), "real TiKV scheduler failed: {status}");
        return;
    }
    assert_eq!(mode, "worker");
    let required = |name| std::env::var(name).unwrap_or_else(|_| panic!("{name} required"));
    let pg: u16 = required("PG59_PG_PORT").parse().unwrap();
    let pg_enabled = match required("PG59_ENABLE_PG").as_str() {
        "1" => true,
        "0" => false,
        other => panic!("invalid PG59_ENABLE_PG {other}"),
    };
    let mysql: u16 = required("PG59_MYSQL_PORT").parse().unwrap();
    let status: u16 = required("PG59_STATUS_PORT").parse().unwrap();
    astersql_domain_serverinfo::SetGlobalServerConfig(astersql_domain_serverinfo::ServerConfig {
        Port: u32::from(mysql),
        StatusPort: u32::from(status),
        ..Default::default()
    });
    let store = astersql_store_driver::TiKVDriver::default()
        .Open(&format!("tikv://{}?disableGC=true", required("PG59_PD")))
        .unwrap();
    assert!(store.has_real_client_runtime());
    let factory =
        astersql_session::runtime::CanonicalSessionFactory::from_tikv_store(store).unwrap();
    let domain = factory.domain().clone();
    assert!(domain.server_info_syncer().is_some());
    let native = factory.create_session();
    if required("PG59_NODE") == "a" {
        native
            .execute("CREATE DATABASE IF NOT EXISTS cat14_59_boot")
            .unwrap();
    }
    struct Driver;
    impl crate::server::ServerDriver for Driver {
        fn name(&self) -> &str {
            "tidb"
        }
    }
    let server = crate::server::Server::new_test(
        crate::server::ServerConfig {
            host: "127.0.0.1".into(),
            port: mysql,
            postgres_port: pg_enabled.then_some(pg),
            status: crate::server::StatusConfig {
                report_status: false,
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(Driver),
    );
    server
        .set_connection_runtime(
            Arc::new(ConcreteSessionDriver::new_for_test(
                domain.clone(),
                BootstrapAuthMode::BootstrapRootAndNativeAccounts,
            )),
            Arc::new(CanonicalConnectionDomain::new(domain.clone())),
        )
        .unwrap();
    server
        .run(Arc::new(crate::runtime::CanonicalServerDomain::new(
            domain.clone(),
        )))
        .unwrap();
    let _close = CloseServer(&server);
    std::fs::write(
        required("PG59_READY"),
        serde_json::json!({
            "pid": std::process::id(), "pg": pg, "mysql": mysql, "node": required("PG59_NODE"),
            "pd": required("PG59_PD"), "pg_enabled": pg_enabled, "counter": native.pg_xid_current_count().unwrap()
        })
        .to_string(),
    )
    .unwrap();
    use std::io::BufRead;
    for command in std::io::stdin().lock().lines() {
        let command = command.unwrap();
        match command.as_str() {
            "mysql" | "mysql-isolated" => {
                let isolated = command == "mysql-isolated";
                let before = native.pg_xid_current_count().unwrap();
                let active_before = if isolated {
                    assert!(domain.active_pg_xids().is_err());
                    None
                } else {
                    Some(domain.active_pg_xids().unwrap())
                };
                // Poison only the disposable fixture's PG counter. Any accidental
                // MySQL access to PG identity state must now fail, even a read.
                let write_counter = |value: Vec<u8>| {
                    domain
                        .storage_handle()
                        .with_storage(|store| {
                            astersql_kv::RunInNewTxn(
                                &astersql_kv::Context::default(),
                                store,
                                false,
                                |_, txn| {
                                    txn.Set(
                                        astersql_meta::transaction_meta_string_key(
                                            b"PgTransactionID",
                                        ),
                                        value.clone(),
                                    )
                                },
                            )
                        })
                        .unwrap();
                };
                if isolated {
                    write_counter(b"unavailable".to_vec());
                    assert!(native.pg_xid_current_count().is_err());
                }
                let started = std::time::Instant::now();
                let mut socket = TcpStream::connect(server.listener_addr().unwrap()).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                mysql_handshake(&mut socket);
                for sql in [
                    "CREATE TABLE IF NOT EXISTS cat14_59_boot.mysql_probe (id INT)",
                    "DELETE FROM cat14_59_boot.mysql_probe",
                    "BEGIN",
                    "INSERT INTO cat14_59_boot.mysql_probe VALUES (7)",
                    "ROLLBACK",
                ] {
                    mysql_query(&mut socket, sql);
                }
                assert!(
                    mysql_query(&mut socket, "SELECT id FROM cat14_59_boot.mysql_probe").is_empty()
                );
                mysql_query(
                    &mut socket,
                    "INSERT INTO cat14_59_boot.mysql_probe VALUES (8)",
                );
                assert_eq!(
                    mysql_query(&mut socket, "SELECT id FROM cat14_59_boot.mysql_probe"),
                    vec![vec![Some(b"8".to_vec())]]
                );
                mysql_packet(&mut socket, 0, &[0x01]);
                let elapsed = started.elapsed();
                if isolated {
                    assert!(native.pg_xid_current_count().is_err());
                    assert!(domain.active_pg_xids().is_err());
                    write_counter(before.to_string().into_bytes());
                } else {
                    assert_eq!(Some(domain.active_pg_xids().unwrap()), active_before);
                }
                assert_eq!(native.pg_xid_current_count().unwrap(), before);
                println!(
                    "PG59_ACK {}",
                    serde_json::json!({"mysql_queries":8,"elapsed_us":elapsed.as_micros(),"pg_counter":before,"active":active_before,"pg_state_unreadable":isolated})
                );
                std::io::stdout().flush().unwrap();
            }
            "stop" => break,
            other => panic!("unknown worker command {other}"),
        }
    }
    server.close();
    domain.close();
}

#[test]
fn cat14_59_xid_probe() {
    const SCRIPT: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/cat14_59/xid_contract.py"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let host = address.ip().to_string();
    let port = address.port().to_string();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_59_boot").unwrap();
        Command::new("python3")
            .arg(SCRIPT)
            .args(["--side", "astersql"])
            .args(["--writer", &host, &port])
            .args(["--other-writer", &host, &port])
            .args(["--reader", &host, &port])
            .args(["--boot-db", "cat14_59_boot"])
            .args([
                "--database",
                "cat14_59_xid",
                "--reader-role",
                "cat14_59_reader",
            ])
            .status()
            .expect("run the cat14_59 libpq probe")
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_59_xid",
        "DROP DATABASE IF EXISTS cat14_59_boot",
        "DROP USER IF EXISTS 'cat14_59_reader'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    for cleanup in cleanup {
        cleanup.unwrap();
    }
    let status = result.unwrap_or_else(|error| std::panic::resume_unwind(error));
    assert!(TcpStream::connect(address).is_err());
    assert!(status.success(), "cat14_59 xid probe failed: {status}");
}

#[test]
fn cat14_63() {
    const BOOT: &str = "cat14_63_boot";
    const WORKFLOW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cat14_63/workflow.py");
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let port = address.port().to_string();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_63_boot").unwrap();
        for phase in ["setup", "workflow"] {
            if phase == "workflow" {
                native
                    .execute("GRANT CREATE,DROP,INSERT,ALTER,INDEX,SELECT ON cat14_63.* TO 'cat14_63_owner'@'%'")
                    .unwrap();
            }
            let output = Command::new("python3")
                .arg(WORKFLOW)
                .args(["127.0.0.1", &port, BOOT, phase])
                .output()
                .unwrap();
            println!("{}", String::from_utf8_lossy(&output.stdout));
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_63",
        "DROP DATABASE IF EXISTS cat14_63_boot",
        "DROP USER IF EXISTS 'cat14_63_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_63_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    if let Err(error) = result {
        for error in cleanup.into_iter().filter_map(Result::err) {
            eprintln!("cat14_63 cleanup: {error}");
        }
        std::panic::resume_unwind(error);
    }
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn cat14_64() {
    const BOOT: &str = "cat14_64_boot";
    const WORKFLOW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cat14_64/workflow.py");
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let port = address.port().to_string();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        native.execute("CREATE DATABASE cat14_64_boot").unwrap();
        native.execute("CREATE DATABASE cat14_64_native").unwrap();
        native.execute("CREATE TABLE cat14_64_native.orm_native (id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY)").unwrap();
        for phase in ["setup", "product", "native-generated"] {
            if phase == "product" {
                native
                    .execute("GRANT CREATE,DROP,INSERT,ALTER,INDEX,SELECT,DELETE ON cat14_64.* TO 'cat14_64_owner'@'%'")
                    .unwrap();
            }
            if phase == "native-generated" {
                native.execute("CREATE TABLE cat14_64_native.orm_native_generated (x INT, y INT GENERATED ALWAYS AS (IFNULL(x,0)) STORED)").unwrap();
            }
            let output = Command::new("python3")
                .arg(WORKFLOW)
                .args(["127.0.0.1", &port, BOOT, phase])
                .output()
                .unwrap();
            println!("{}", String::from_utf8_lossy(&output.stdout));
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }));
    server.close();
    let cleanup = [
        "DROP DATABASE IF EXISTS cat14_64",
        "DROP DATABASE IF EXISTS cat14_64_boot",
        "DROP DATABASE IF EXISTS cat14_64_native",
        "DROP USER IF EXISTS 'cat14_64_reader'@'%'",
        "DROP USER IF EXISTS 'cat14_64_owner'@'%'",
    ]
    .map(|sql| native.execute(sql));
    domain.close();
    if let Err(error) = result {
        for error in cleanup.into_iter().filter_map(Result::err) {
            eprintln!("cat14_64 cleanup: {error}");
        }
        std::panic::resume_unwind(error);
    }
    for result in cleanup {
        result.unwrap();
    }
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn pg_core_libpq_insert_readback() {
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let database = format!("pg_core_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    // Capture spawn/client failures until after teardown; the server guard also
    // closes listeners and their sessions if setup or cleanup panics.
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg_core_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env_remove("PG_JDBC_LIBRARIES")
        .env_remove("PG_JAVA")
        .env_remove("JAVA_HOME")
        .env_remove("CLASSPATH")
        .output();
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    assert!(TcpStream::connect(address).is_err(), "PG listener leaked");
    let output = result.expect("Python 3 is required for the independent libpq client");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "independent libpq workflow failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn pg_scalar_04() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_bool_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-boolean-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    println!("PG_BOOLEAN_EVIDENCE_DIR={}", evidence.display());
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-before.json"),
        serde_json::to_vec(&baseline).unwrap(),
    )
    .unwrap();
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "boolean-differential".into(),
            ])
            .env("PG_BOOLEAN_EVIDENCE_DIR", &evidence)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_BOOLEAN_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    let actual = mysql_query(
        &mut mysql,
        "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation",
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
    assert_eq!(
        actual,
        vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
    );
    assert!(status.success(), "boolean differential failed");
    assert!(middle, "missing MySQL middle checkpoint");
}

#[test]
fn pg_scalar_15() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_numeric15_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-numeric15-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    println!("PG_NUMERIC15_EVIDENCE_DIR={}", evidence.display());
    let decimal_check = |socket: &mut TcpStream| {
        mysql_packet(
            socket,
            0,
            b"\x03SELECT CAST('12.340' AS DECIMAL(8,3)), CAST(NULL AS DECIMAL(8,3))",
        );
        assert_eq!(mysql_read(socket), vec![2]);
        let columns = (0..2).map(|_| mysql_read(socket)).collect::<Vec<_>>();
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let row = mysql_read(socket);
        assert_eq!(row, b"\x0612.340\xfb");
        let eof = mysql_read(socket);
        assert_eq!(&eof[..3], &[0xfe, 0, 0]);
        assert!(mysql_query(socket, "SHOW WARNINGS").is_empty());
        (columns, row)
    };
    let decimal_baseline = decimal_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-decimal-before.json"),
        serde_json::to_vec(&decimal_baseline).unwrap(),
    )
    .unwrap();
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-before.json"),
        serde_json::to_vec(&baseline).unwrap(),
    )
    .unwrap();
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "numeric15-differential".into(),
            ])
            .env("PG_NUMERIC15_EVIDENCE_DIR", &evidence)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_NUMERIC15_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            assert_eq!(decimal_check(&mut mysql), decimal_baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    assert_eq!(decimal_check(&mut mysql), decimal_baseline);
    let actual = mysql_query(
        &mut mysql,
        "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation",
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
    assert_eq!(
        actual,
        vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
    );
    assert!(status.success(), "numeric15 differential failed");
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["cases"], 82);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
    assert!(middle, "missing MySQL middle checkpoint");
}

#[test]
fn pg_scalar_20() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_float20_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-float20-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    println!("PG_FLOAT20_EVIDENCE_DIR={}", evidence.display());
    mysql_query(
        &mut mysql,
        "CREATE TABLE pg_scalar_20_mysql (f FLOAT, d DOUBLE)",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO pg_scalar_20_mysql VALUES (1.5,1.5)",
    );
    let float_check = |socket: &mut TcpStream| {
        mysql_packet(socket, 0, b"\x03SELECT f,d FROM pg_scalar_20_mysql");
        assert_eq!(mysql_read(socket), vec![2]);
        let metadata = (0..2).map(|_| mysql_read(socket)).collect::<Vec<_>>();
        for (column, expected) in metadata.iter().zip([4, 5]) {
            let mut offset = 0;
            for _ in 0..6 {
                offset += 1 + usize::from(column[offset]);
            }
            assert_eq!(column[offset], 12);
            assert_eq!(column[offset + 7], expected);
        }
        assert_eq!(mysql_read(socket)[0], 0xfe);
        assert_eq!(mysql_read(socket), b"\x031.5\x031.5");
        let eof = mysql_read(socket);
        assert_eq!(&eof[..3], &[0xfe, 0, 0]);
        assert!(mysql_query(socket, "SHOW WARNINGS").is_empty());
        metadata
    };
    let float_baseline = float_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-float-before.json"),
        serde_json::to_vec(&float_baseline).unwrap(),
    )
    .unwrap();
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-before.json"),
        serde_json::to_vec(&baseline).unwrap(),
    )
    .unwrap();
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "float20-differential".into(),
            ])
            .env("PG_FLOAT20_EVIDENCE_DIR", &evidence)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_FLOAT20_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            assert_eq!(float_check(&mut mysql), float_baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    assert_eq!(float_check(&mut mysql), float_baseline);
    let actual = mysql_query(
        &mut mysql,
        "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation",
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
    assert_eq!(
        actual,
        vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
    );
    assert!(status.success(), "float20 differential failed");
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert!(summary["cases"].as_u64().unwrap() >= 100);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
    assert!(middle, "missing MySQL middle checkpoint");
}

#[test]
fn pg_scalar_24() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_text24_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-text24-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    println!("PG_TEXT24_EVIDENCE_DIR={}", evidence.display());
    mysql_query(
        &mut mysql,
        "CREATE TABLE pg_scalar_24_mysql (f CHAR(3), d VARCHAR(3))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO pg_scalar_24_mysql VALUES ('a  ','a  ')",
    );
    let text_check = |socket: &mut TcpStream| {
        mysql_packet(socket, 0, b"\x03SELECT f,d FROM pg_scalar_24_mysql");
        assert_eq!(mysql_read(socket), vec![2]);
        let metadata = (0..2).map(|_| mysql_read(socket)).collect::<Vec<_>>();
        for (column, expected) in metadata.iter().zip([254, 253]) {
            let mut offset = 0;
            for _ in 0..6 {
                offset += 1 + usize::from(column[offset]);
            }
            assert_eq!(column[offset], 12);
            assert_eq!(column[offset + 7], expected);
            assert_eq!(&column[offset + 1..offset + 3], &46u16.to_le_bytes());
            assert_eq!(&column[offset + 3..offset + 7], &12u32.to_le_bytes());
            assert_eq!(&column[offset + 8..offset + 11], &[0, 0, 0]);
        }
        assert_eq!(mysql_read(socket)[0], 0xfe);
        assert_eq!(mysql_read(socket), b"\x03a  \x03a  ");
        let eof = mysql_read(socket);
        assert_eq!(&eof[..3], &[0xfe, 0, 0]);
        assert!(mysql_query(socket, "SHOW WARNINGS").is_empty());
        metadata
    };
    let text_baseline = text_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-text-before.json"),
        serde_json::to_vec(&text_baseline).unwrap(),
    )
    .unwrap();
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-before.json"),
        serde_json::to_vec(&baseline).unwrap(),
    )
    .unwrap();
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "text24-differential".into(),
            ])
            .env("PG_TEXT24_EVIDENCE_DIR", &evidence)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_TEXT24_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            assert_eq!(text_check(&mut mysql), text_baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    assert_eq!(text_check(&mut mysql), text_baseline);
    let actual = mysql_query(
        &mut mysql,
        "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation",
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
    assert_eq!(
        actual,
        vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
    );
    assert!(status.success(), "text24 differential failed");
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert!(summary["cases"].as_u64().unwrap() >= 60);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
    assert!(middle, "missing MySQL middle checkpoint");
}

#[test]
fn pg_scalar_28() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_bytea28_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-bytea28-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    println!("PG_BYTEA28_EVIDENCE_DIR={}", evidence.display());
    mysql_query(
        &mut mysql,
        "CREATE TABLE pg_scalar_28_mysql (v VARBINARY(4))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO pg_scalar_28_mysql VALUES (X'00aaff00')",
    );
    let text_check = |socket: &mut TcpStream| {
        mysql_packet(socket, 0, b"\x03SELECT v FROM pg_scalar_28_mysql");
        assert_eq!(mysql_read(socket), vec![1]);
        let metadata = mysql_read(socket);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        assert_eq!(mysql_read(socket), b"\x04\x00\xaa\xff\x00");
        assert_eq!(&mysql_read(socket)[..3], &[0xfe, 0, 0]);
        assert!(mysql_query(socket, "SHOW WARNINGS").is_empty());
        metadata
    };
    let text_baseline = text_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-text-before.json"),
        serde_json::to_vec(&text_baseline).unwrap(),
    )
    .unwrap();
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-before.json"),
        serde_json::to_vec(&baseline).unwrap(),
    )
    .unwrap();
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "bytea28-differential".into(),
            ])
            .env("PG_BYTEA28_EVIDENCE_DIR", &evidence)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_BYTEA28_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            assert_eq!(text_check(&mut mysql), text_baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    assert_eq!(text_check(&mut mysql), text_baseline);
    let actual = mysql_query(
        &mut mysql,
        "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation",
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
    assert_eq!(
        actual,
        vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
    );
    assert!(status.success(), "bytea28 differential failed");
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert!(summary["cases"].as_u64().unwrap() >= 60);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
    assert!(middle, "missing MySQL middle checkpoint");
}

#[test]
fn pg_scalar_14() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_integer14_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-integer14-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    println!("PG_INTEGER14_EVIDENCE_DIR={}", evidence.display());
    mysql_query(
        &mut mysql,
        &format!(
            "CREATE TABLE {database}.unsigned_source (id INT PRIMARY KEY,a TINYINT UNSIGNED,b SMALLINT UNSIGNED,c MEDIUMINT UNSIGNED,d INT UNSIGNED,e BIGINT UNSIGNED)"
        ),
    );
    mysql_query(
        &mut mysql,
        &format!(
            "INSERT INTO {database}.unsigned_source VALUES (1,0,0,0,0,0),(2,255,65535,16777215,4294967295,18446744073709551615),(3,NULL,NULL,NULL,NULL,NULL)"
        ),
    );
    let unsigned_check = |socket: &mut TcpStream| {
        mysql_packet(
            socket,
            0,
            format!("\x03SELECT a,b,c,d,e FROM {database}.unsigned_source ORDER BY a").as_bytes(),
        );
        assert_eq!(mysql_read(socket), vec![5]);
        let columns = (0..5).map(|_| mysql_read(socket)).collect::<Vec<_>>();
        for (column, expected_type) in columns.iter().zip([1, 2, 9, 3, 8]) {
            let mut offset = 0;
            for _ in 0..6 {
                let length = usize::from(column[offset]);
                assert!(length < 251);
                offset += length + 1;
            }
            assert_eq!(column[offset], 12);
            assert_eq!(column[offset + 7], expected_type);
            let flags = u16::from_le_bytes([column[offset + 8], column[offset + 9]]);
            assert_ne!(flags & 32, 0, "source UnsignedFlag must survive PG reads");
        }
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let rows = (0..3).map(|_| mysql_read(socket)).collect::<Vec<_>>();
        let eof = mysql_read(socket);
        assert_eq!(&eof[..3], &[0xfe, 0, 0]);
        assert_eq!(rows[0], vec![0xfb; 5]);
        assert_eq!(rows[1], b"\x010\x010\x010\x010\x010");
        assert_eq!(
            rows[2],
            b"\x03255\x0565535\x0816777215\x0a4294967295\x1418446744073709551615"
        );
        assert!(mysql_query(socket, "SHOW WARNINGS").is_empty());
        (columns, rows)
    };
    let unsigned_baseline = unsigned_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-unsigned-before.json"),
        serde_json::to_vec(&unsigned_baseline).unwrap(),
    )
    .unwrap();
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    std::fs::write(
        evidence.join("mysql-before.json"),
        serde_json::to_vec(&baseline).unwrap(),
    )
    .unwrap();
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "integer14-differential".into(),
            ])
            .env("PG_INTEGER14_EVIDENCE_DIR", &evidence)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_INTEGER14_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            assert_eq!(unsigned_check(&mut mysql), unsigned_baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    assert_eq!(unsigned_check(&mut mysql), unsigned_baseline);
    let actual = mysql_query(
        &mut mysql,
        "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation",
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
    assert_eq!(
        actual,
        vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
    );
    assert!(status.success(), "integer14 differential failed");
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["cases"], 226);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
    assert!(middle, "missing MySQL middle checkpoint");
}

#[test]
fn pg_core_libpq_integer_differential() {
    use std::io::BufRead;
    use std::process::Stdio;

    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-core-evidence")
        .join(&run);
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    std::fs::create_dir(&evidence).unwrap();
    println!("PG_CORE_EVIDENCE_DIR={}", evidence.display());
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repository)
        .output()
        .expect("git HEAD is required for provenance");
    assert!(head.status.success());
    let build = serde_json::json!({
        "head": String::from_utf8(head.stdout).unwrap().trim(),
        "path": std::env::current_exe().unwrap(),
        "profile": "cargo-test-default-features",
        "storage": "CreateAnalyzeSession test storage",
        "authentication": "InsecureRootOnly"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let database = format!("pg_diff_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mysql_address = server.listener_addr().unwrap();
    // Declared before the child guard: on unwind, Python finishes its cleanup first.
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = || {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped": dropped,
            "postgres_port_closed": TcpStream::connect(address).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    };
    let cleanup_guard = Cleanup(cleanup);
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let sql = "SELECT id, CAST('-17' AS SIGNED) FROM public.client_isolation";
        let actual = mysql_query(mysql, sql);
        let record = serde_json::json!({"run": run, "case_id": phase,
            "side": "mysql", "attempt": 1, "input": {"command": sql},
            "observation": {"rows": actual}, "outcome": "bypass_health"});
        use std::fs::OpenOptions;
        let mut archive = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.join("mysql.jsonl"))
            .unwrap();
        writeln!(archive, "{record}").unwrap();
        archive.sync_all().unwrap();
        assert_eq!(
            actual,
            vec![vec![Some(b"31".to_vec()), Some(b"-17".to_vec())]]
        );
    };
    checkpoint(&mut mysql, "before");
    struct ChildGuard(std::process::Child, std::path::PathBuf);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint even if a MySQL assertion panics,
            // allowing its finally block to clean the reference endpoint as well.
            drop(self.0.stdin.take());
            if let Ok(status) = self.0.wait() {
                let _ = std::fs::write(
                    &self.1,
                    serde_json::json!({
                    "success": status.success(), "code": status.code(), "status": status.to_string()})
                    .to_string(),
                );
            }
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "integer-differential".into(),
            ])
            .env("PG_CORE_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("Python 3 is required"),
        evidence.join("child-exit.json"),
    );
    let stdout = child.0.stdout.take().unwrap();
    let mut middle = false;
    for line in std::io::BufReader::new(stdout).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_DIFFERENTIAL_MID" {
            checkpoint(&mut mysql, "during");
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    checkpoint(&mut mysql, "after");
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success": status.success(), "code": status.code(), "status": status.to_string()}).to_string(),
    )
    .unwrap();
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    assert_eq!(cleanup["database_dropped"], true);
    assert_eq!(cleanup["postgres_port_closed"], true);
    assert_eq!(cleanup["mysql_port_closed"], true);
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["run"], run);
    if std::env::var("PG_CORE_INJECT_CLEANUP_FAILURE").as_deref() == Ok("reference") {
        assert!(
            !status.success(),
            "cleanup failure must fail the Python client"
        );
        assert_eq!(summary["passed"], false);
        assert_eq!(summary["cleanup_ok"], false);
        assert_eq!(summary["unique_effective"], 0);
        assert!(summary["failed"].as_u64().unwrap() >= 1);
    } else {
        assert!(status.success(), "integer differential client failed");
        assert_eq!(summary["passed"], true);
        assert_eq!(summary["discovered"], 104);
        assert_eq!(summary["executed"], 104);
        assert_eq!(summary["unique_effective"], 101);
        assert_eq!(summary["self_checks"], 3);
        assert!(summary["assertions"].as_u64().unwrap() > 0);
        for field in ["failed", "exceptions", "timeouts", "skipped", "ignored"] {
            assert_eq!(summary[field], 0, "unexpected {field}");
        }
    }
    let mysql_records: Vec<serde_json::Value> =
        std::fs::read_to_string(evidence.join("mysql.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(mysql_records.len(), 3);
    for (record, phase) in mysql_records.iter().zip(["before", "during", "after"]) {
        assert_eq!(record["run"], run);
        assert_eq!(record["case_id"], phase);
        assert_eq!(record["outcome"], "bypass_health");
    }
    assert!(middle, "missing middle MySQL checkpoint");
    let matrix_status = Command::new("python3")
        .args(["-c", "import sys; from pg_core_evidence import finalize_capabilities; finalize_capabilities(sys.argv[1])"])
        .arg(&evidence)
        .current_dir(repository.join("pkg/server/testdata"))
        .status()
        .unwrap();
    assert!(matrix_status.success(), "capability finalization failed");
    let matrix: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("capabilities.json")).unwrap())
            .unwrap();
    assert_eq!(matrix["run"], run);
    assert_eq!(
        matrix["capabilities"]["mysql.bypass_health"]["status"],
        "unverified"
    );
    let eligible: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("provenance-gate.json")).unwrap(),
    )
    .unwrap();
    let support = eligible["eligible"] == true && summary["passed"] == true;
    for (key, capability) in matrix["capabilities"].as_object().unwrap() {
        if key != "mysql.bypass_health" {
            assert_eq!(
                capability["status"],
                if support { "supported" } else { "unverified" },
                "{key}"
            );
        }
    }

    println!(
        "MySQL SELECT/CAST before, during and after PG; prepared regression and listener cleanup passed"
    );
}

pub(super) fn start_client_server(
    domain: Arc<astersql_domain::Domain>,
    postgres_port: Option<u16>,
) -> Arc<crate::server::Server> {
    start_client_server_with_auth(domain, postgres_port, BootstrapAuthMode::InsecureRootOnly)
}

fn start_client_server_with_auth(
    domain: Arc<astersql_domain::Domain>,
    postgres_port: Option<u16>,
    auth: BootstrapAuthMode,
) -> Arc<crate::server::Server> {
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(domain.clone(), auth));
    struct Driver;
    impl crate::server::ServerDriver for Driver {
        fn name(&self) -> &str {
            "tidb"
        }
    }
    let server = crate::server::Server::new_test(
        crate::server::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            postgres_port,
            status: crate::server::StatusConfig {
                report_status: false,
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(Driver),
    );
    server
        .set_connection_runtime(
            driver,
            Arc::new(CanonicalConnectionDomain::new(domain.clone())),
        )
        .unwrap();
    server
        .run(Arc::new(crate::runtime::CanonicalServerDomain::new(domain)))
        .unwrap();
    server
}

fn run_clients(pg_enabled: bool) {
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let ui_port = std::env::var("PG_DATAGRIP_UI_PORT").ok().map(|port| {
        port.parse::<u16>()
            .expect("PG_DATAGRIP_UI_PORT must be a port")
    });
    let database = if ui_port.is_some() {
        "pg_datagrip_ui".into()
    } else {
        format!("pg_clients_{}_{}", std::process::id(), u8::from(pg_enabled))
    };
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for sql in [
        format!("CREATE TABLE {database}.client_view_base (id INT)"),
        format!(
            "CREATE VIEW `{database}`.`client_view_live` AS SELECT id FROM `{database}`.`client_view_base`"
        ),
        format!("CREATE TABLE {database}.client_isolation (id INT)"),
        format!("INSERT INTO {database}.client_isolation VALUES (17)"),
    ] {
        native.execute(&sql).unwrap();
    }
    if ui_port.is_some() {
        native.execute(&format!("CREATE TABLE {database}.dg_ui_structure (id INT PRIMARY KEY, note VARCHAR(30) NOT NULL DEFAULT 'ready', UNIQUE KEY note_unique (note, id))")).unwrap();
    }
    let view_source = format!("SELECT id FROM `{database}`.`client_view_base`");
    let server = start_client_server(domain, pg_enabled.then_some(ui_port.unwrap_or(0)));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr();
    let mut mysql = TcpStream::connect(server.listener_addr().unwrap()).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_isolation(&mut mysql);
    let Some(address) = address else {
        assert!(!pg_enabled);
        mysql_query(&mut mysql, "DROP DATABASE public");
        mysql_packet(&mut mysql, 0, &[0x01]);
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
        return;
    };
    if ui_port.is_some() {
        let control = std::path::PathBuf::from(
            std::env::var("PG_DATAGRIP_UI_CONTROL")
                .expect("PG_DATAGRIP_UI_CONTROL must name a temporary control file"),
        );
        assert!(!control.exists(), "UI control file must be fresh");
        println!(
            "DATAGRIP_UI_READY pid={} port={} database={} table=dg_ui_structure",
            std::process::id(),
            address.port(),
            database
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(1200);
        while !control.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(control.exists(), "DataGrip UI session timed out");
        std::fs::remove_file(control).unwrap();
    }
    // The real libpq and JDBC clients use disjoint temporary object names and
    // only share catalog reads, so run the independent client workflows while
    // the same server fixture is alive instead of paying their latency serially.
    let (result, jdbc_result) = std::thread::scope(|scope| {
        let libpq = scope.spawn(|| {
            Command::new("python3")
                .arg("-c")
                .arg(LIBPQ_WORKFLOW)
                .arg(address.port().to_string())
                .arg(crate::pg_catalog::DATABASES_SQL)
                .args([
                    DATAGRIP_VIEW_SOURCES_SQL,
                    DATAGRIP_FUNCTION_SOURCES_SQL,
                    DATAGRIP_RELATIONS_SQL,
                ])
                .args([database.as_str(), view_source.as_str()])
                .output()
        });
        let jdbc_result = run_jdbc(address.port(), &database, &view_source);
        (
            libpq.join().expect("libpq workflow thread panicked"),
            jdbc_result,
        )
    });
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id FROM public.client_isolation"),
        vec![vec![Some(b"31".to_vec())]]
    );
    mysql_query(&mut mysql, "DROP DATABASE public");
    // The authenticated MySQL connection stays usable after the PG workload.
    mysql_packet(&mut mysql, 0, &[0x0e]); // COM_PING
    assert_eq!(mysql_read(&mut mysql).first(), Some(&0));
    mysql_packet(&mut mysql, 0, &[0x01]); // COM_QUIT
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    let output = result.expect("Python 3 is required to call the external libpq client");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "external libpq workflow failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    jdbc_result.unwrap();
}

fn jdbc_source_command(
    java: impl AsRef<std::ffi::OsStr>,
    library: &std::path::Path,
    source: &std::path::Path,
) -> Command {
    let mut command = Command::new(java);
    command.arg("--class-path").arg(library).arg(source);
    command
}

fn run_jdbc(port: u16, database: &str, view_source: &str) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|e| e.to_string())?;
    let libraries = std::env::var_os("PG_JDBC_LIBRARIES")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_else(|| ["42.7.13", "42.7.3"].iter().map(|version| {
            std::path::PathBuf::from(&home).join(format!("Library/Application Support/JetBrains/DataGrip2025.1/jdbc-drivers/PostgreSQL/{version}/org/postgresql/postgresql/{version}/postgresql-{version}.jar"))
        }).collect());
    let java = std::env::var("PG_JAVA").unwrap_or_else(|_| {
        "/Applications/DataGrip.app/Contents/jbr/Contents/Home/bin/java".into()
    });
    let directory =
        std::env::temp_dir().join(format!("pg-introspection-{}-{port}", std::process::id()));
    std::fs::create_dir(&directory).map_err(|e| e.to_string())?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let source = directory.join("PgIntrospection.java");
    std::fs::write(&source, JDBC_WORKFLOW).map_err(|e| e.to_string())?;
    if libraries.is_empty() {
        return Err("PG_JDBC_LIBRARIES must include a real installed JDBC driver".into());
    }
    for library in &libraries {
        if !library.is_file() {
            return Err(format!(
                "missing installed PostgreSQL JDBC driver: {}",
                library.display()
            ));
        }
    }
    let outputs = std::thread::scope(|scope| {
        let workers = libraries
            .iter()
            .enumerate()
            .map(|(index, library)| {
                let java = &java;
                let source = &source;
                scope.spawn(move || {
                    jdbc_source_command(java, library, source)
                        .arg(port.to_string())
                        .args([
                            DATAGRIP_VIEW_SOURCES_SQL,
                            DATAGRIP_FUNCTION_SOURCES_SQL,
                            DATAGRIP_RELATIONS_SQL,
                        ])
                        .args([database, view_source])
                        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg_datagrip"))
                        .arg(index.to_string())
                        .output()
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("JDBC workflow thread panicked"))
            .collect::<Vec<_>>()
    });
    let mut failures = Vec::new();
    for output in outputs {
        let output = output.map_err(|e| format!("start installed Java runtime: {e}"))?;
        println!("{}", String::from_utf8_lossy(&output.stdout));
        if !output.status.success() {
            failures.push(format!(
                "JDBC workflow failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

const JDBC_WORKFLOW: &str = r#"
import java.sql.*;
import java.nio.file.*;
import org.postgresql.util.PGobject;
class PgIntrospection {
    static void check(boolean ok, String message) { if (!ok) throw new AssertionError(message); }
    static String viewSource;
    static void verify(ResultSet rows, int count, boolean view) throws Exception {
        check(rows.getMetaData().getColumnCount() == count, "Describe column count");
        if (view) {
            check(rows.next(), "real view missing");
            check(rows.getString(1).equals("v"), "view kind");
            check(rows.getLong(2) > 0, "view oid");
            check(rows.getString(3).equals(viewSource), "persisted SELECT source: " + rows.getString(3));
        }
        check(!rows.next(), "unexpected introspection rows");
    }
    public static void main(String[] args) throws Exception {
        viewSource = args[5];
        String parseTable = "jdbc_parse_ddl_" + args[7];
        String liveTableName = "jdbc_client_live_" + args[7];
        String options = "sslmode=disable&gssEncMode=disable&prepareThreshold=1&connectTimeout=5&socketTimeout=10";
        try (Connection c = DriverManager.getConnection("jdbc:postgresql://127.0.0.1:"+args[0]+"/"+args[4]+"?"+options, "root", ""); Statement s = c.createStatement()) {
            // Preserve the installed driver defaults for binary parameters/results.
            System.out.println("installed PostgreSQL JDBC " + c.getMetaData().getDriverVersion() + "; " + options);
            long namespace;
            try (ResultSet r = s.executeQuery("select oid from pg_namespace where nspname='public'")) { check(r.next(), "public missing"); namespace = r.getLong(1); }
            for (int i=1; i<=3; i++) {
                try (ResultSet r = s.executeQuery(args[i].replace("?", Long.toString(namespace)))) { verify(r, i==1?3:i==2?5:3, i==1); }
                try (PreparedStatement p = c.prepareStatement(args[i])) {
                    PGobject oid = new PGobject(); oid.setType("oid"); oid.setValue(Long.toString(namespace)); p.setObject(1, oid);
                    check(p.getMetaData().getColumnCount() == (i==2?5:3), "Statement Describe");
                    for (int repeat=0; repeat<2; repeat++) { try (ResultSet r=p.executeQuery()) { verify(r, i==2?5:3, i==1); } }
                    p.setLong(1, namespace);
                    for (int repeat=0; repeat<2; repeat++) { try (ResultSet r=p.executeQuery()) { verify(r, i==2?5:3, i==1); } }
                    p.setNull(1, Types.OTHER, "oid"); try (ResultSet r=p.executeQuery()) { verify(r, i==2?5:3, false); }
                    oid.setValue("4294967295"); p.setObject(1, oid); try (ResultSet r=p.executeQuery()) { verify(r, i==2?5:3, false); }
                }
            }
            try (PreparedStatement p=c.prepareStatement("SELECT relname FROM pg_class WHERE relname='"+parseTable+"'")) {
                check(p.getMetaData().getColumnCount()==1, "Parse-before-DDL Describe");
                try(ResultSet r=p.executeQuery()) { check(!r.next(), "before DDL rows"); }
                s.execute("CREATE TABLE public."+parseTable+" (id INT)");
                try { try(ResultSet r=p.executeQuery()) { check(r.next() && r.getString(1).equals(parseTable) && !r.next(), "live rows after DDL"); } }
                finally { s.execute("DROP TABLE public."+parseTable); }
                try(ResultSet r=p.executeQuery()) { check(!r.next(), "live rows after DROP"); }
            }
            s.execute("CREATE TABLE public."+liveTableName+" (id INT PRIMARY KEY, note VARCHAR(30))");
            try {
                try (PreparedStatement p=c.prepareStatement("SELECT c.oid, c.relname='"+liveTableName+"' AS matched, i.indkey, i.indclass, i.indoption FROM pg_class c JOIN pg_index i ON i.indrelid=c.oid WHERE c.relname='"+liveTableName+"'")) {
                    for (int repeat=0;repeat<3;repeat++) { try (ResultSet r=p.executeQuery()) {
                        check(r.next() && r.getLong(1)>0 && r.getBoolean(2), "default binary catalog identity");
                        check(r.getString(3).equals("1"), "int2vector contents");
                        check(r.getString(4)!=null && r.getArray(5)!=null, "catalog vector/array contents");
                        check(!r.next(), "single primary index");
                    } }
                }
                long liveTable, liveIndex;
                try (ResultSet r=s.executeQuery("SELECT c.oid, i.indexrelid FROM pg_class c JOIN pg_index i ON i.indrelid=c.oid WHERE c.relname='"+liveTableName+"'")) {
                    check(r.next(), "live structure identity"); liveTable=r.getLong(1); liveIndex=r.getLong(2);
                }
                boolean fullFailed=false;
                try (var files=Files.list(Path.of(args[6]))) {
                    var queries=files.filter(f -> f.toString().endsWith(".sql")).sorted().toList();
                    check(queries.size()==27, "frozen DataGrip query count: "+queries.size());
                    for (Path file : queries) {
                        try {
                            String sql=Files.readString(file);
                            for (int mode=0;mode<2;mode++) {
                                try (PreparedStatement p=c.prepareStatement(mode==0?sql.replace("?", Long.toString(namespace)):sql)) {
                                    if (mode==1) for (int parameter=1;parameter<=p.getParameterMetaData().getParameterCount();parameter++) p.setLong(parameter, namespace);
                                    for (int repeat=0;repeat<2;repeat++) { try (ResultSet r=p.executeQuery()) {
                                        int count=r.getMetaData().getColumnCount(); check(count>0, "empty Describe: "+file);
                                        boolean found=false;
                                        while (r.next()) {
                                            for (int col=1;col<=count;col++) r.getObject(col);
                                            String name=file.getFileName().toString();
                                            if (name.equals("1869280142.sql") && liveTableName.equals(r.getString("table_name"))) { check(r.getLong("table_id")>0, "real table OID"); found=true; }
                                            if (name.equals("1869280153.sql") && "PRIMARY".equals(r.getString("index_name"))) { check(r.getBoolean("is_primary") && r.getLong("index_id")>0, "real primary index"); found=true; }
                                            if (name.equals("1869280154.sql") && r.getLong("table_id")==liveTable && "p".equals(r.getString("con_kind"))) { check(r.getArray("con_columns")!=null && r.getLong("index_id")==liveIndex, "primary constraint columns/identity"); found=true; }
                                            if (name.equals("RetrieveColumns.sql") && r.getLong("table_id")==liveTable && "note".equals(r.getString("column_name"))) { check(r.getInt("column_position")==2 && "character varying(30)".equals(r.getString("type_spec")), "real column structure"); found=true; }
                                            if (name.equals("RetrieveIndexColumns.sql") && r.getLong("index_id")==liveIndex) { check(r.getInt("column_position")==1 && r.getBoolean("in_key"), "real index column"); found=true; }
                                        }
                                        String name=file.getFileName().toString();
                                        if (name.equals("1869280142.sql") || name.equals("1869280153.sql") || name.equals("1869280154.sql") || name.equals("RetrieveColumns.sql") || name.equals("RetrieveIndexColumns.sql")) check(found, "real structure missing: "+file);
                                    } }
                                }
                            }
                            System.out.println("full DataGrip SQL passed: "+file.getFileName());
                        } catch (SQLException | AssertionError e) {
                            fullFailed=true; System.out.println("full DataGrip SQL FAILED: "+file.getFileName()+": "+e);
                        }
                    }
                }
                try (PreparedStatement p=c.prepareStatement("INSERT INTO public."+liveTableName+" VALUES (?, ?)")) { p.setInt(1, 7); p.setNull(2, Types.VARCHAR); check(p.executeUpdate()==1, "prepared insert count"); }
                try (PreparedStatement p=c.prepareStatement("SELECT note FROM public."+liveTableName+" WHERE id=?")) { p.setInt(1,7); try(ResultSet r=p.executeQuery()) { check(r.next() && r.getString(1)==null && r.wasNull() && !r.next(), "prepared NULL row"); } }
                try (PreparedStatement p=c.prepareStatement("UPDATE public."+liveTableName+" SET note=? WHERE id=?")) { p.setString(1,"updated"); p.setInt(2,7); check(p.executeUpdate()==1, "prepared update count"); }
                try (PreparedStatement p=c.prepareStatement("SELECT note FROM public."+liveTableName+" WHERE id=?")) { p.setInt(1,7); try(ResultSet r=p.executeQuery()) { check(r.next() && r.getString(1).equals("updated") && !r.next(), "prepared update row"); } }
                try (PreparedStatement p=c.prepareStatement("DELETE FROM public."+liveTableName+" WHERE id=?")) { p.setInt(1,7); check(p.executeUpdate()==1, "prepared delete count"); }
                try (ResultSet r=s.executeQuery("SELECT id FROM public."+liveTableName)) { check(!r.next(), "delete row"); }
                try { s.executeQuery("SELECT oid FROM pg_catalog.pg_missing"); throw new AssertionError("missing catalog accepted"); } catch (SQLException e) { check("42P01".equals(e.getSQLState()), e.toString()); }
                try (ResultSet r=s.executeQuery("SELECT 1")) { check(r.next() && r.getInt(1)==1, "error recovery"); }
                check(!fullFailed, "full DataGrip SQL acceptance failed; see per-query evidence");
            } finally { s.execute("DROP TABLE public."+liveTableName); }
            System.out.println("JDBC original introspection Statement/PreparedStatement, oid/NULL/boundary, Describe/Parse-before-DDL, public CRUD, SQLSTATE 42P01 and recovery passed");
        }
    }
}
"#;

pub(super) fn mysql_read(socket: &mut TcpStream) -> Vec<u8> {
    let mut header = [0; 4];
    socket.read_exact(&mut header).unwrap();
    let length =
        usize::from(header[0]) | (usize::from(header[1]) << 8) | (usize::from(header[2]) << 16);
    assert!(length < 1 << 20);
    let mut body = vec![0; length];
    socket.read_exact(&mut body).unwrap();
    body
}
pub(super) fn mysql_packet(socket: &mut TcpStream, sequence: u8, body: &[u8]) {
    let length = body.len();
    socket
        .write_all(&[
            length as u8,
            (length >> 8) as u8,
            (length >> 16) as u8,
            sequence,
        ])
        .unwrap();
    socket.write_all(body).unwrap();
}
pub(super) fn mysql_handshake(socket: &mut TcpStream) {
    assert_eq!(mysql_read(socket).first(), Some(&10));
    let capabilities: u32 = (1 << 9) | (1 << 15) | (1 << 19);
    let mut response = capabilities.to_le_bytes().to_vec();
    response.extend_from_slice(&(64_u32 << 20).to_le_bytes());
    response.push(45);
    response.extend_from_slice(&[0; 23]);
    response.extend_from_slice(b"root\0\0mysql_native_password\0");
    mysql_packet(socket, 1, &response);
    assert_eq!(mysql_read(socket).first(), Some(&0));
}

// Use the same real MySQL connection while the independent PG listener is live.
// Native `public` remains an ordinary database, not the PG current-db mapping.
fn mysql_isolation(socket: &mut TcpStream) {
    for sql in [
        "CREATE DATABASE public",
        "CREATE TABLE public.client_isolation (id INT)",
        "INSERT INTO public.client_isolation VALUES (31)",
        "USE public",
    ] {
        assert!(mysql_query(socket, sql).is_empty(), "{sql}");
    }
    assert_eq!(
        mysql_query(socket, "SELECT id FROM client_isolation"),
        vec![vec![Some(b"31".to_vec())]]
    );
    mysql_query(socket, "BEGIN");
    mysql_query(socket, "UPDATE client_isolation SET id=32");
    mysql_query(socket, "ROLLBACK");
    assert_eq!(
        mysql_query(socket, "SELECT id FROM public.client_isolation"),
        vec![vec![Some(b"31".to_vec())]]
    );
    mysql_query(socket, "USE test");
    assert_eq!(
        mysql_query(socket, "SELECT id FROM public.client_isolation"),
        vec![vec![Some(b"31".to_vec())]]
    );
    mysql_packet(socket, 0, b"\x02public"); // COM_INIT_DB
    assert_eq!(mysql_read(socket)[0], 0);
    mysql_query(socket, "BEGIN");
    mysql_query(socket, "UPDATE client_isolation SET id=33");
    mysql_query(socket, "COMMIT");
    assert_eq!(
        mysql_query(socket, "SELECT id FROM client_isolation"),
        vec![vec![Some(b"33".to_vec())]]
    );
    mysql_query(socket, "UPDATE client_isolation SET id=31");
    let mut request = vec![0x16]; // COM_STMT_PREPARE
    request.extend_from_slice(b"SELECT id FROM public.client_isolation WHERE id=?");
    mysql_packet(socket, 0, &request);
    let prepared = mysql_read(socket);
    assert_eq!(prepared[0], 0, "{prepared:?}");
    let id = &prepared[1..5];
    let columns = u16::from_le_bytes(prepared[5..7].try_into().unwrap());
    let parameters = u16::from_le_bytes(prepared[7..9].try_into().unwrap());
    assert_eq!((columns, parameters), (1, 1));
    for count in [parameters, columns] {
        for _ in 0..count {
            mysql_read(socket);
        }
        assert_eq!(mysql_read(socket)[0], 0xfe);
    }
    let mut execute = vec![0x17]; // COM_STMT_EXECUTE with a real integer parameter
    execute.extend_from_slice(id);
    execute.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
    execute.extend_from_slice(&31_i32.to_le_bytes());
    mysql_packet(socket, 0, &execute);
    assert_eq!(mysql_read(socket), vec![1]);
    mysql_read(socket); // column definition
    assert_eq!(mysql_read(socket)[0], 0xfe);
    let row = mysql_read(socket);
    assert_eq!(&row[..2], &[0, 0]); // binary row, no NULL columns
    assert_eq!(i32::from_le_bytes(row[2..6].try_into().unwrap()), 31);
    assert_eq!(mysql_read(socket)[0], 0xfe);
    let mut close = vec![0x19];
    close.extend_from_slice(id);
    mysql_packet(socket, 0, &close);
    println!(
        "MySQL native public database, USE, rollback, real relation rows and prepared integer parameter passed"
    );
}

pub(super) fn mysql_query(socket: &mut TcpStream, sql: &str) -> Vec<Vec<Option<Vec<u8>>>> {
    let mut packet = vec![3];
    packet.extend_from_slice(sql.as_bytes());
    mysql_packet(socket, 0, &packet);
    let head = mysql_read(socket);
    assert_ne!(head[0], 0xff, "{sql}: {}", String::from_utf8_lossy(&head));
    if head[0] == 0 {
        return Vec::new();
    }
    let count = usize::from(head[0]);
    assert!(count < 251);
    for _ in 0..count {
        mysql_read(socket);
    }
    assert_eq!(mysql_read(socket)[0], 0xfe);
    let mut rows = Vec::new();
    loop {
        let row = mysql_read(socket);
        if row[0] == 0xfe && row.len() < 9 {
            break;
        }
        assert_ne!(row[0], 0xff, "{sql}: {row:?}");
        let mut offset = 0;
        let values = (0..count)
            .map(|_| {
                let length = row[offset];
                offset += 1;
                if length == 251 {
                    None
                } else {
                    assert!(length < 251);
                    let value = row[offset..offset + usize::from(length)].to_vec();
                    offset += usize::from(length);
                    Some(value)
                }
            })
            .collect();
        assert_eq!(offset, row.len());
        rows.push(values);
    }
    rows
}

// DataGrip 2025.1.3 database log, 2026-10-03 08:45:58, session 1533977248.
// Keep JDBC display SQL verbatim; the client workflow converts the sole ?
// to a literal for Query or $1 for Parse, without changing inactive comments.
// Statement 1869279758.
const DATAGRIP_VIEW_SOURCES_SQL: &str = r#"select
       T.relkind as view_kind,
       T.oid as view_id,
       pg_catalog.pg_get_viewdef(T.oid, true) as source_text
from pg_catalog.pg_class T
  join pg_catalog.pg_namespace N on T.relnamespace = N.oid
where N.oid = ?::oid
  and T.relkind in ('m','v')
  --  and T.relname in ( :[*f_names] )
  --  and (pg_catalog.age(T.xmin) <= #SRCTXAGE or exists(
  --  select A.attrelid from pg_catalog.pg_attribute A where A.attrelid = T.oid and pg_catalog.age(A.xmin) <= #SRCTXAGE))
"#;

// Statement 1869279759.
const DATAGRIP_FUNCTION_SOURCES_SQL: &str = r#"with system_languages as ( select oid as lang
                           from pg_catalog.pg_language
                           where lanname in ('c','internal') )
select oid as id,
       pg_catalog.pg_get_function_arguments(oid) as arguments_def,
       pg_catalog.pg_get_function_result(oid) as result_def,
       pg_catalog.pg_get_function_sqlbody(oid) /* null */ as sqlbody_def,
       prosrc as source_text
from pg_catalog.pg_proc
where pronamespace = ?::oid
  --  and pg_proc.proname in ( :[*f_names] )
  --  and pg_catalog.age(xmin) <= #SRCTXAGE
  and not (prokind = 'a') /* proisagg */
  and prolang not in (select lang from system_languages)
  and prosrc is not null
"#;

// Statement 1869279760.
const DATAGRIP_RELATIONS_SQL: &str = r#"select D.objid as dependent_id,
       D.refobjid as owner_id,
       D.refobjsubid as owner_subobject_id
from pg_depend D
  join pg_class C_SEQ on D.objid    = C_SEQ.oid and D.classid    = 'pg_class'::regclass::oid
  join pg_class C_TAB on D.refobjid = C_TAB.oid and D.refclassid = 'pg_class'::regclass::oid
where C_SEQ.relkind = 'S'
  and C_TAB.relkind = 'r'
  and D.refobjsubid <> 0
  and (D.deptype = 'a' or D.deptype = 'i')
  and C_TAB.relnamespace = ?::oid
order by owner_id
"#;

const LIBPQ_WORKFLOW: &str = r#"
import ctypes as c, ctypes.util, os, sys
library = os.environ.get('PG_LIBPQ_LIBRARY')
if not library:
    library = '/opt/homebrew/opt/libpq/lib/libpq.dylib' if sys.platform == 'darwin' else ctypes.util.find_library('pq')
assert library, 'install PostgreSQL libpq 18 or set PG_LIBPQ_LIBRARY'
pq = c.CDLL(library)
def api(name, result, *args):
    fn = getattr(pq, name)
    fn.restype, fn.argtypes = result, args
    return fn
ptr, text, integer = c.c_void_p, c.c_char_p, c.c_int
version = api('PQlibVersion', integer)
assert version() >= 180000, 'protocol 3.2 requires libpq 18'
print('external PostgreSQL libpq version:', version(), flush=True)
connect = api('PQconnectdb', ptr, text)
status = api('PQstatus', integer, ptr)
error = api('PQerrorMessage', text, ptr)
finish = api('PQfinish', None, ptr)
protocol = api('PQfullProtocolVersion', integer, ptr)
parameter_status = api('PQparameterStatus', text, ptr, text)
server_version = api('PQserverVersion', integer, ptr)
execute = api('PQexec', ptr, ptr, text)
params = api('PQexecParams', ptr, ptr, text, integer, c.POINTER(c.c_uint), c.POINTER(text), c.POINTER(integer), c.POINTER(integer), integer)
close_prepared = api('PQclosePrepared', ptr, ptr, text)
prepare = api('PQprepare', ptr, ptr, text, text, integer, c.POINTER(c.c_uint))
describe = api('PQdescribePrepared', ptr, ptr, text)
prepared_execute = api('PQexecPrepared', ptr, ptr, text, integer, c.POINTER(text), c.POINTER(integer), c.POINTER(integer), integer)
result_status = api('PQresultStatus', integer, ptr)
result_error = api('PQresultErrorMessage', text, ptr)
rows = api('PQntuples', integer, ptr)
columns = api('PQnfields', integer, ptr)
value = api('PQgetvalue', text, ptr, integer, integer)
is_null = api('PQgetisnull', integer, ptr, integer, integer)
field_name = api('PQfname', text, ptr, integer)
field_type = api('PQftype', c.c_uint, ptr, integer)
error_field = api('PQresultErrorField', text, ptr, integer)
clear = api('PQclear', None, ptr)
txn = api('PQtransactionStatus', integer, ptr)
cancel_create = api('PQcancelCreate', ptr, ptr)
cancel_blocking = api('PQcancelBlocking', integer, ptr)
cancel_finish = api('PQcancelFinish', None, ptr)
base_conninfo = f'host=127.0.0.1 port={sys.argv[1]} user=root dbname={sys.argv[6]} sslmode=disable gssencmode=disable connect_timeout=5'
for options, expected_protocol in [('', 30000), (' min_protocol_version=3.2 max_protocol_version=3.2', 30002)]:
    conninfo = base_conninfo + options
    conn = connect(conninfo.encode())
    assert conn
    try:
        assert status(conn) == 0, error(conn).decode()
        assert protocol(conn) == expected_protocol, protocol(conn)
        assert parameter_status(conn, b'server_version') == b'18.0 (AsterSQL)'
        assert server_version(conn) == 180000, server_version(conn)
        def query(sql, expected=None, parameter=None, metadata=None, extended=False, sqlstate=None, parameter_oid=23, null_parameter=False, binary_parameter=False):
            if extended:
                result = params(conn, sql.encode(), 0, None, None, None, None, 0)
            elif parameter is None and not null_parameter:
                result = execute(conn, sql.encode())
            else:
                oids = (c.c_uint * 1)(parameter_oid)
                payload = None if null_parameter else (int(parameter).to_bytes(4, 'big') if binary_parameter else str(parameter).encode())
                values = (text * 1)(payload)
                lengths = (integer * 1)(0 if payload is None else len(payload))
                formats = (integer * 1)(int(binary_parameter))
                result = params(conn, sql.encode(), 1, oids, values, lengths, formats, 0)
            assert result
            try:
                if sqlstate is not None:
                    assert result_status(result) == 7, result_status(result)
                    assert error_field(result, ord('C')) == sqlstate.encode(), result_error(result).decode()
                    return
                assert result_status(result) in (1, 2), result_error(result).decode()
                if metadata is not None:
                    actual_metadata = [(field_name(result, col).decode(), field_type(result, col)) for col in range(columns(result))]
                    assert actual_metadata == metadata, (sql, actual_metadata, metadata)
                actual = [[None if is_null(result, r, col) else value(result, r, col).decode() for col in range(columns(result))] for r in range(rows(result))]
                if expected is not None:
                    assert actual == expected, (sql, actual, expected)
                return actual
            finally:
                clear(result)
        for invalid_info in [conninfo.replace('user=root', 'user=intruder')]:
            invalid = connect(invalid_info.encode())
            try:
                assert status(invalid) != 0, 'invalid identity must be rejected'
            finally:
                finish(invalid)
        query('SELECT 1', [['1']])
        query('SELECT id FROM public.client_isolation', [['17']])
        # Source SQL remains frozen. Functions have no native stored-program rows;
        # native independent sequences have no auto/internal column ownership.
        # Use the real current namespace ID; no catalog rows are mocked.
        namespace_id = int(query("select oid from pg_catalog.pg_namespace where nspname = 'public'")[0][0])
        for label, displayed, simple_state, parse_state in zip(
                ['RetrieveViewSources', 'RetrieveFunctionSources', 'RetrieveRelations'],
                sys.argv[3:6], [None, None, None], [None, None, None]):
            assert displayed.count('?') == 1, label
            source_metadata = {
                'RetrieveViewSources': [('view_kind', 25), ('view_id', 26), ('source_text', 25)],
                'RetrieveFunctionSources': [('id', 26), ('arguments_def', 25), ('result_def', 25), ('sqlbody_def', 25), ('source_text', 25)],
                'RetrieveRelations': [('dependent_id', 26), ('owner_id', 26), ('owner_subobject_id', 23)],
            }.get(label)
            source_rows = None
            if label == 'RetrieveViewSources':
                view_oid = query("select oid from pg_class where relname = 'client_view_live'")[0][0]
                source_rows = [['v', view_oid, sys.argv[7]]]
            query(displayed.replace('?', str(namespace_id)), sqlstate=simple_state,
                  expected=source_rows if source_rows is not None else [] if source_metadata else None, metadata=source_metadata)
            query('SELECT 1', [['1']])
            query(displayed.replace('?', '$1'), parameter=namespace_id,
                  parameter_oid=26, sqlstate=parse_state,
                  expected=source_rows if source_rows is not None else [] if source_metadata else None, metadata=source_metadata)
            query('SELECT 1', [['1']])
            query(displayed.replace('?', '$1'), parameter_oid=26, null_parameter=True, expected=[], metadata=source_metadata)
            query(displayed.replace('?', '$1'), parameter=4294967295, parameter_oid=26, expected=[], metadata=source_metadata)
            query(displayed.replace('?', '$1'), parameter=namespace_id, parameter_oid=26, binary_parameter=True,
                  expected=source_rows if source_rows is not None else [], metadata=source_metadata)
            query(displayed.replace('?', '$1'), parameter_oid=26, null_parameter=True, binary_parameter=True, expected=[], metadata=source_metadata)
            query(displayed.replace('?', '$1'), parameter=4294967295, parameter_oid=26, binary_parameter=True, expected=[], metadata=source_metadata)
            print(f'{expected_protocol}: {label}: Query/Execute(oid 26)={source_rows if source_rows is not None else "typed empty result"}; recovery passed', flush=True)
        for extended in [False, True]:
            for expression in ['pg_get_viewdef(NULL, true)', 'pg_get_viewdef(4294967295::oid, true)', 'pg_get_viewdef(oid, NULL)']:
                query(f"SELECT {expression} AS source_text FROM pg_class WHERE relname='client_view_live'", [[None]], metadata=[('source_text',25)], extended=extended)
            query("SELECT pg_get_viewdef(oid, 'wrong') FROM pg_class", sqlstate='0A000', extended=extended)
            query('SELECT 1', [['1']], extended=extended)
        # PQprepare performs Parse; PQdescribePrepared checks Statement Describe.
        # Keep this statement over DDL and read live rows at each Execute.
        ddl_sql = b"SELECT relname FROM pg_class WHERE relname='pg_parse_ddl_live'"
        result = prepare(conn, b'live_catalog', ddl_sql, 0, None)
        try: assert result_status(result)==1, result_error(result).decode()
        finally: clear(result)
        result = describe(conn, b'live_catalog')
        try:
            assert result_status(result)==1, result_error(result).decode()
            assert columns(result)==1 and field_name(result,0)==b'relname' and field_type(result,0)==19
        finally: clear(result)
        def live_rows():
            result = prepared_execute(conn,b'live_catalog',0,None,None,None,0)
            try:
                assert result_status(result)==2, result_error(result).decode()
                return [[value(result,r,col).decode() for col in range(columns(result))] for r in range(rows(result))]
            finally: clear(result)
        assert live_rows()==[]
        query('CREATE TABLE public.pg_parse_ddl_live (id INT)')
        try: assert live_rows()==[['pg_parse_ddl_live']]
        finally: query('DROP TABLE public.pg_parse_ddl_live')
        assert live_rows()==[]
        result = close_prepared(conn, b'live_catalog')
        try: assert result_status(result)==1, result_error(result).decode()
        finally: clear(result)
        print(f'{expected_protocol}: NULL/boundary view definitions, oid parameters, Describe and Parse-before-DDL live Execute passed', flush=True)
        namespace_sql = """select N.oid::bigint as id, N.xmin as state_number, nspname as name,
            D.description, pg_catalog.pg_get_userbyid(N.nspowner) as "owner"
            from pg_catalog.pg_namespace N left join pg_catalog.pg_description D on N.oid = D.objoid
            order by case when nspname = pg_catalog.current_schema() then -1::bigint else N.oid::bigint end"""
        tablespace_sql = 'SELECT oid::bigint AS id, spcname AS name, pg_catalog.pg_get_userbyid(spcowner) AS "owner", spcacl, spcoptions FROM pg_catalog.pg_tablespace ORDER BY oid'
        query('CREATE DATABASE pg_client_catalog_live')
        query('CREATE TABLE public.pg_client_relation_live (id INT)')
        for extended in [False, True]:
            relations = query("SELECT oid, relname, relnamespace, relkind FROM pg_class WHERE relname = 'pg_client_relation_live'", metadata=[('oid', 26), ('relname', 19), ('relnamespace', 26), ('relkind', 25)], extended=extended)
            assert len(relations) == 1 and relations[0][1:] == ['pg_client_relation_live', str(namespace_id), 'r'], relations
            assert int(relations[0][0]) > 0, relations
            databases = query(sys.argv[2], metadata=[('id', 20), ('name', 25), ('description', 25), ('is_template', 16), ('allow_connections', 16), ('owner', 25)], extended=extended)
            assert databases[0][1] == sys.argv[6], databases
            assert any(r[1] == 'pg_client_catalog_live' for r in databases), databases
            assert all(int(r[0]) != 0 and r[2:] == [None, 'f', 't', None] for r in databases), databases
            assert [int(r[0]) for r in databases[1:]] == sorted(int(r[0]) for r in databases[1:]), databases
            namespaces = query(namespace_sql, metadata=[('id', 20), ('state_number', 20), ('name', 19), ('description', 25), ('owner', 19)], extended=extended)
            assert namespaces[0][2] == 'public', namespaces
            assert {r[2] for r in namespaces} == {'public', 'pg_catalog'}, namespaces
            assert all(int(r[0]) > 0 and r[1] is None and r[3:] == [None, 'root'] for r in namespaces), namespaces
            assert [int(r[0]) for r in namespaces[1:]] == sorted(int(r[0]) for r in namespaces[1:]), namespaces
            assert len({r[0] for r in namespaces}) == len(namespaces)
            query(tablespace_sql, [], metadata=[('id', 20), ('name', 19), ('owner', 19), ('spcacl', 1034), ('spcoptions', 1009)], extended=extended)
            # Extracted from DataGrip PgIntroQueries.sql: the ID-only probe is
            # supported; full introspection requires features beyond this phase.
            query('select oid::bigint from pg_catalog.pg_tablespace', [], metadata=[('oid', 20)], extended=extended)
            full_tablespace_sql = 'select T.oid::bigint as id, T.spcname as name, T.xmin as state_number, pg_catalog.pg_get_userbyid(T.spcowner) as owner, pg_catalog.pg_tablespace_location(T.oid) as location, T.spcoptions as options, D.description as comment from pg_catalog.pg_tablespace T left join pg_catalog.pg_shdescription D on D.objoid = T.oid'
            query(full_tablespace_sql, extended=extended, sqlstate='0A000')
            query('SELECT 1', [['1']], extended=extended)
            for sql, state in [('SELECT oid FROM pg_catalog.pg_missing', '42P01'), ('SELECT oid FROM pg_catalog.pg_namespace GROUP BY oid', '0A000'), ('SELECT (', '42601')]:
                query(sql, extended=extended, sqlstate=state)
                query('SELECT 1', [['1']], extended=extended)
        query('DROP TABLE public.pg_client_relation_live')
        query('DROP DATABASE pg_client_catalog_live')
        assert not any(r[1] == 'pg_client_catalog_live' for r in query(sys.argv[2]))
        query('CREATE TABLE pg_real_client (id INT PRIMARY KEY, v VARCHAR(30))')
        query("INSERT INTO pg_real_client VALUES (1, 'one')")
        query("UPDATE pg_real_client SET v = 'two' WHERE id = 1")
        query('SELECT v FROM pg_real_client WHERE id = $1', [['two']], parameter=1)
        query('BEGIN')
        assert txn(conn) == 2
        query("INSERT INTO pg_real_client VALUES (2, 'committed')")
        query('COMMIT')
        assert txn(conn) == 0
        query('BEGIN')
        query("UPDATE pg_real_client SET v = 'rolled back' WHERE id = 1")
        query('ROLLBACK')
        assert txn(conn) == 0
        query('SELECT v FROM pg_real_client ORDER BY id', [['two'], ['committed']])
        query('BEGIN')
        query("INSERT INTO pg_real_client VALUES (1, 'duplicate')", sqlstate='23505')
        assert txn(conn) == 3
        query('SELECT 1', sqlstate='25P02')
        query('COMMIT', sqlstate='25P02')
        assert txn(conn) == 3
        query('ROLLBACK')
        assert txn(conn) == 0
        query('SELECT v FROM pg_real_client ORDER BY id', [['two'], ['committed']])
        query('BEGIN')
        query('CREATE TABLE pg_transactional_ddl (id INT)', sqlstate='0A000')
        assert txn(conn) == 3
        query('ROLLBACK')
        assert txn(conn) == 0
        query('DELETE FROM pg_real_client WHERE id = 2')
        query('SELECT id FROM pg_real_client', [['1']])
        # libpq owns the version-specific BackendKeyData/CancelRequest framing.
        # An idle cancel must complete without poisoning the next query.
        cancel = cancel_create(conn)
        assert cancel
        try:
            assert cancel_blocking(cancel) == 1
        finally:
            cancel_finish(cancel)
        query('SELECT 1', [['1']])
        query('DROP TABLE pg_real_client')
        print(f'{expected_protocol}: startup, catalogs (simple/extended metadata, NULL, rows, ordering), error recovery, CRUD, typed parameters, I/T/E transactions and idle cancel passed', flush=True)
    finally:
        finish(conn)
"#;

#[test]
fn pg_dialect_01_libpq() {
    pg_dialect_libpq(1);
}

#[test]
fn pg_dialect_02_libpq() {
    pg_dialect_libpq(2);
}

#[test]
fn pg_dialect_03_libpq() {
    pg_dialect_libpq(3);
}

#[test]
fn pg_dialect_04_libpq() {
    pg_dialect_libpq(4);
}

#[test]
fn pg_dialect_05_libpq() {
    pg_dialect_libpq(5);
}

#[test]
fn pg_dialect_06_libpq() {
    pg_dialect_libpq(6);
}

#[test]
fn pg_dialect_07_libpq() {
    pg_dialect_libpq(7);
}

#[test]
fn pg_dialect_08_libpq() {
    pg_dialect_libpq(8);
}

#[test]
fn pg_dialect_09_libpq() {
    pg_dialect_libpq(9);
}

#[test]
fn pg_dialect_10_libpq() {
    pg_dialect_libpq(10);
}

#[test]
fn pg_dialect_11_libpq() {
    pg_dialect_libpq(11);
}

#[test]
fn pg_dialect_12_libpq() {
    pg_dialect_libpq(12);
}

#[test]
fn pg_dialect_13_libpq() {
    pg_dialect_libpq(13);
}

#[test]
fn pg_dialect_14_libpq() {
    pg_dialect_libpq(14);
}

#[test]
fn pg_dialect_15_libpq() {
    pg_dialect_libpq(15);
}

#[test]
fn pg_dialect_16_libpq() {
    pg_dialect_libpq(16);
}

#[test]
fn pg_dialect_17_libpq() {
    pg_dialect_libpq(17);
}

#[test]
fn pg_dialect_18_libpq() {
    pg_dialect_libpq(18);
}

#[test]
fn pg_dialect_19_libpq() {
    pg_dialect_libpq(19);
}

#[test]
fn pg_dialect_20_libpq() {
    pg_dialect_libpq(20);
}

#[test]
fn pg_dialect_21_libpq() {
    pg_dialect_libpq(21);
}

#[test]
fn pg_dialect_22_libpq() {
    pg_dialect_libpq(22);
}

#[test]
fn pg_dialect_23_libpq() {
    pg_dialect_libpq(23);
}

#[test]
fn pg_dialect_26_libpq() {
    pg_dialect_libpq(26);
}

#[test]
fn pg_dialect_25_libpq() {
    pg_dialect_libpq(25);
}

#[test]
fn pg_dialect_24_libpq() {
    pg_dialect_libpq(24);
}

fn pg_dialect_jsonl(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read evidence {}: {error}", path.display()))
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("parse evidence {}: {error}", path.display()))
        })
        .collect()
}

fn pg_dialect_records<'a>(
    records: &'a [serde_json::Value],
    case_id: &str,
    side: &str,
) -> Vec<&'a serde_json::Value> {
    records
        .iter()
        .filter(|record| record["case_id"] == case_id && record["side"] == side)
        .collect()
}

fn pg_dialect_07_origins_match(
    description: &serde_json::Value,
    expected_relation_oid: u64,
    has_base_column: bool,
) -> bool {
    let Some(origins) = description["table_origins"].as_array() else {
        return false;
    };
    if has_base_column {
        origins.len() == 1
            && origins[0][0].as_u64() == Some(expected_relation_oid)
            && origins[0][1] == 1
    } else {
        origins.is_empty()
    }
}

fn pg_dialect_07_audit(evidence: &std::path::Path) -> serde_json::Value {
    use std::collections::{HashMap, HashSet};

    let summary_path = evidence.join("summary.json");
    let mut summary: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&summary_path).expect("Python evidence summary"),
    )
    .expect("Python evidence summary JSON");
    let cases: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("cases.json")).expect("task 7 case registry"),
    )
    .expect("task 7 case registry JSON");
    let cases = cases.as_array().expect("task 7 case registry array");
    assert!(
        cases.len() >= 6,
        "task 7 requires at least six registered cases"
    );
    assert_eq!(summary["cases"].as_u64(), Some(cases.len() as u64));
    assert_eq!(summary["provenance_ok"], true);
    assert_eq!(summary["failures"], serde_json::json!([]));

    let aster = pg_dialect_jsonl(&evidence.join("aster.jsonl"));
    let reference = pg_dialect_jsonl(&evidence.join("reference.jsonl"));
    let mysql = pg_dialect_jsonl(&evidence.join("mysql.jsonl"));
    let mysql_local: Vec<serde_json::Value> =
        std::fs::read_to_string(evidence.join("mysql-local.jsonl"))
            .expect("task 7 MySQL local evidence")
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .expect("task 7 MySQL local evidence JSON")
            })
            .filter(|record| record["mysql_on_duplicate_prepared"] == true)
            .collect();
    let provenance: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("provenance.json")).expect("task 7 provenance"),
    )
    .expect("task 7 provenance JSON");
    let mysql_identity: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("mysql-reference.json")).expect("MySQL identity"),
    )
    .expect("MySQL identity JSON");
    let ref_cleanup: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("reference-cleanup.json")).expect("PG cleanup"),
    )
    .expect("PG cleanup JSON");
    let rust_cleanup: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("rust-cleanup.json")).expect("server cleanup"),
    )
    .expect("server cleanup JSON");
    let child_exit: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(evidence.join("child-exit.json")).expect("Python child exit"),
    )
    .expect("Python child exit JSON");

    assert_eq!(child_exit["success"], true);
    assert_eq!(ref_cleanup["cleanup_ok"], true);
    assert_eq!(ref_cleanup["reference_schema_dropped"], true);
    assert_eq!(ref_cleanup["local_rows_preserved"], true);
    assert_eq!(ref_cleanup["reference_rows_preserved"], true);
    assert_eq!(rust_cleanup["database_dropped"], true);
    assert_eq!(rust_cleanup["postgres_port_closed"], true);
    assert_eq!(rust_cleanup["mysql_port_closed"], true);
    assert_eq!(
        mysql_identity["identity"][0]
            .as_str()
            .unwrap()
            .split('\t')
            .next(),
        Some("8.4.7")
    );
    assert_eq!(
        mysql_identity["identity"][1],
        "\tutf8mb4\tutf8mb4_general_ci"
    );
    assert_eq!(mysql_identity["sql_mode"], "");
    assert_eq!(mysql_identity["character_set_connection"], "utf8mb4");
    assert_eq!(mysql_identity["collation_connection"], "utf8mb4_general_ci");
    assert_eq!(provenance["target_version"], "18.6");
    assert_eq!(provenance["reference"]["server_version_num"], "180006");
    assert_eq!(provenance["client"]["PQlibVersion"], 180000);
    assert!(
        !provenance["source"]["workspace_sha256"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(
        !provenance["build"]["sha256"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(
        !provenance["reference_build"]["source_sha256"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(
        !provenance["reference_build"]["binary_sha256"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert_eq!(provenance["mysql_reference"]["version"], "8.4.7");
    assert!(
        !provenance["mysql_reference"]["image_digest"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );

    let mysql_by_case: HashMap<&str, &serde_json::Value> = mysql_local
        .iter()
        .map(|record| {
            (
                record["case_id"].as_str().expect("MySQL local case ID"),
                record,
            )
        })
        .collect();
    assert_eq!(
        mysql_by_case.len(),
        mysql_local.len(),
        "duplicate MySQL local case record"
    );
    assert_eq!(
        mysql_local.len(),
        cases.len(),
        "one local MySQL bypass record per registered case"
    );

    let aster_relation_record = pg_dialect_records(&aster, "fixture_relation_oid", "aster");
    let reference_relation_record =
        pg_dialect_records(&reference, "fixture_relation_oid", "reference");
    assert_eq!(aster_relation_record.len(), 1);
    assert_eq!(reference_relation_record.len(), 1);
    let aster_relation_oid: u64 = aster_relation_record[0]["observation"]["rows"][0][0]
        .as_str()
        .expect("Aster relation OID")
        .parse()
        .expect("numeric Aster relation OID");
    let reference_relation_oid: u64 = reference_relation_record[0]["observation"]["rows"][0][0]
        .as_str()
        .expect("reference relation OID")
        .parse()
        .expect("numeric reference relation OID");
    assert!(aster_relation_oid > 0 && reference_relation_oid > 0);
    for (records, side) in [(&aster, "aster"), (&reference, "reference")] {
        let attributes = pg_dialect_records(records, "fixture_relation_attributes", side);
        assert_eq!(attributes.len(), 1);
        assert_eq!(attributes[0]["observation"]["status"], 2);
        assert_eq!(
            attributes[0]["observation"]["rows"],
            serde_json::json!([["1", "id"]])
        );
        let expected_oid = if side == "aster" {
            aster_relation_oid
        } else {
            reference_relation_oid
        }
        .to_string();
        assert!(
            attributes[0]["input"]["sql"]
                .as_str()
                .unwrap()
                .contains(&expected_oid)
        );
    }

    let mut unique_ids = HashSet::new();
    let mut valid_parse_describe_ids = HashSet::new();
    let mut negative_parse_ids = HashSet::new();
    let mut simple_gate_ids = HashSet::new();
    let mut execute_gate_ids = HashSet::new();
    let mut mysql_rejection_ids = HashSet::new();
    let mut metadata_origin_ids = HashSet::new();
    let mut explicit_parameter_ids = HashSet::new();
    let mut full_dml_semantic_success_ids = HashSet::new();
    let mut case_audit = Vec::new();

    let state_is_31 = |record: &serde_json::Value| {
        record["observation"]["status"] == 2
            && record["observation"]["rows"] == serde_json::json!([["31"]])
    };
    let recovery_is_healthy = |record: &serde_json::Value| {
        record["observation"]["status"] == 2
            && record["observation"]["state"] == ""
            && record["observation"]["rows"] == serde_json::json!([["1"]])
            && record["observation"]["transaction_after"] == "I"
    };

    for case in cases {
        let case_id = case["case_id"].as_str().expect("registered case ID");
        assert!(
            unique_ids.insert(case_id.to_string()),
            "duplicate registered case {case_id}"
        );
        let valid = case["kind"] == "valid";
        let original_sql = case["input"]["sql"]
            .as_str()
            .expect("registered source SQL");
        let reference_sql = case["reference_sql"]
            .as_str()
            .expect("mapped PG source SQL");
        let reference_relation = case["object_mapping"]["reference"]
            .as_str()
            .expect("mapped PostgreSQL relation");
        let mysql_sql = original_sql.replace("public.t", "t").replace("$1", "31");
        assert_eq!(case["input"]["phase"], "PQprepare");
        assert_eq!(case["encoding"], "UTF8");
        assert_eq!(case["timezone"], "UTC");
        assert_eq!(case["search_path"], "public");
        assert_eq!(case["initial_state"], "I");
        assert_eq!(
            case["object_mapping"]["aster"]
                .as_str()
                .unwrap()
                .ends_with(".t"),
            true
        );
        assert_eq!(
            case["object_mapping"]["reference"]
                .as_str()
                .unwrap()
                .ends_with(".t"),
            true
        );
        assert_eq!(
            reference_sql,
            original_sql.replace("public.t", reference_relation)
        );
        assert_eq!(case["source_relation_oid"]["aster"], aster_relation_oid);
        assert_eq!(
            case["source_relation_oid"]["reference"],
            reference_relation_oid
        );
        assert_eq!(case["source_attributes"]["aster"]["id"], 1);
        assert_eq!(case["source_attributes"]["reference"]["id"], 1);
        if valid {
            assert_eq!(
                case["input"]["parameter_oids"],
                case["execution_input"]["parameter_oids"]
            );
            assert_eq!(case["execution_input"]["phase"], "PQexecPrepared");
            assert_eq!(
                case["execution_input"]["parameter_formats"]
                    .as_array()
                    .unwrap()
                    .len(),
                case["execution_input"]["parameter_oids"]
                    .as_array()
                    .unwrap()
                    .len()
            );
        } else {
            assert!(case["execution_input"].is_null());
        }
        let mysql_case = mysql_by_case[case_id];
        let mysql_reference: Vec<&serde_json::Value> = mysql
            .iter()
            .filter(|record| record["case_id"] == case_id && record["side"] == "mysql")
            .collect();
        assert_eq!(
            mysql_reference.len(),
            1,
            "one external MySQL outcome for {case_id}"
        );
        let mysql_outcome = &mysql_reference[0]["observation"];
        assert_eq!(
            mysql_outcome["error_code"], 1064,
            "MySQL 8.4.7 rejection for {case_id}"
        );
        assert_eq!(
            mysql_outcome["sqlstate"], "42000",
            "MySQL SQLSTATE for {case_id}"
        );
        assert_eq!(mysql_outcome["sql_mode"], "");
        assert_eq!(mysql_outcome["character_set"], "utf8mb4");
        assert_eq!(mysql_outcome["collation"], "utf8mb4_general_ci");
        assert_eq!(mysql_outcome["column_metadata"][0], "id");
        assert_eq!(mysql_outcome["column_metadata"][1], "int");
        assert_eq!(mysql_outcome["column_metadata"][2], "NO");
        assert_eq!(mysql_outcome["column_metadata"][3], "PRI");
        assert_eq!(mysql_outcome["row_before"], "31");
        assert_eq!(mysql_outcome["row_after"], "31");
        assert_eq!(mysql_outcome["recovery"], "1");
        assert_eq!(mysql_outcome["legal_prepare_error_count"], 0);
        assert_eq!(mysql_outcome["subprocess_exited"], true);
        assert_eq!(mysql_outcome["temporary_connection_closed"], true);
        assert!(
            mysql_outcome["legal_prepare_sql"]
                .as_str()
                .unwrap()
                .contains("ON DUPLICATE KEY UPDATE")
        );
        assert!(mysql_outcome["error"].as_str().unwrap().contains("near '"));
        assert_eq!(mysql_case["mysql_error_code"], 1064);
        assert_eq!(mysql_case["mysql_sqlstate"], "42000");
        assert_eq!(mysql_case["postgresql_sql"], original_sql);
        assert_eq!(mysql_case["mysql_sql"], mysql_sql);
        assert_eq!(mysql_case["before"], serde_json::json!([[[51, 49]]]));
        assert_eq!(
            mysql_case["before"], mysql_case["after"],
            "local MySQL state for {case_id}"
        );
        assert_eq!(
            mysql_case["recovery"],
            serde_json::json!([[[49]]]),
            "local MySQL recovery for {case_id}"
        );
        assert_eq!(mysql_case["mysql_on_duplicate_prepared"], true);
        assert_eq!(mysql_case["mysql_on_duplicate_prepare_packet"][0], 0);
        assert_eq!(mysql_case["mysql_on_duplicate_prepare_columns"], 0);
        assert_eq!(mysql_case["mysql_on_duplicate_prepare_parameters"], 0);
        assert_eq!(mysql_case["mysql_on_duplicate_statement_closed"], true);
        let packet = mysql_case["packet"].as_array().expect("MySQL error packet");
        assert_eq!(packet.first().and_then(|byte| byte.as_u64()), Some(255));
        assert_eq!(packet.get(1).and_then(|byte| byte.as_u64()), Some(40));
        assert_eq!(packet.get(2).and_then(|byte| byte.as_u64()), Some(4));
        mysql_rejection_ids.insert(case_id.to_string());

        let reference_parse: Vec<&serde_json::Value> =
            pg_dialect_records(&reference, case_id, "reference")
                .into_iter()
                .filter(|record| record["input"]["phase"] == "PQprepare")
                .collect();
        let local_parse: Vec<&serde_json::Value> = pg_dialect_records(&aster, case_id, "aster")
            .into_iter()
            .filter(|record| record["input"]["phase"] == "PQprepare")
            .collect();
        assert_eq!(reference_parse.len(), 1, "one PG18 Parse/Prepare per case");
        assert_eq!(local_parse.len(), 2, "two Aster endpoints per case");
        assert_eq!(reference_parse[0]["input"]["sql"], reference_sql);
        assert_eq!(
            reference_parse[0]["input"]["parameter_oids"],
            case["input"]["parameter_oids"]
        );
        assert!(local_parse.iter().all(|record| {
            record["input"]["sql"] == original_sql
                && record["input"]["parameter_oids"] == case["input"]["parameter_oids"]
        }));
        let endpoints: HashSet<&str> = local_parse
            .iter()
            .map(|record| {
                record["observation"]["endpoint"]
                    .as_str()
                    .expect("Aster endpoint")
            })
            .collect();
        assert_eq!(endpoints, HashSet::from(["aster", "aster_b"]));

        if valid {
            for record in reference_parse.iter().chain(local_parse.iter()) {
                assert_eq!(
                    record["observation"]["status"], 1,
                    "successful Prepare for {case_id}"
                );
                assert_eq!(
                    record["observation"]["state"], "",
                    "successful Prepare SQLSTATE for {case_id}"
                );
                assert_eq!(record["observation"]["transaction_after"], "I");
            }
            let reference_describe_id = format!("{case_id}_describe");
            let reference_describe =
                pg_dialect_records(&reference, &reference_describe_id, "reference");
            let local_describe = pg_dialect_records(&aster, &reference_describe_id, "aster");
            assert_eq!(
                reference_describe.len(),
                1,
                "one PG18 Describe for {case_id}"
            );
            assert_eq!(
                local_describe.len(),
                2,
                "Describe on both Aster endpoints for {case_id}"
            );
            let expected_metadata = &case["describe_expected"];
            let has_base_column = case_id == "omitted_target";
            let descriptions = reference_describe
                .iter()
                .map(|description| (*description, reference_relation_oid))
                .chain(
                    local_describe
                        .iter()
                        .map(|description| (*description, aster_relation_oid)),
                );
            for (description, expected_relation_oid) in descriptions {
                let observed = &description["observation"];
                assert_eq!(observed["status"], 1, "Describe status for {case_id}");
                assert_eq!(observed["state"], "", "Describe SQLSTATE for {case_id}");
                assert_eq!(
                    observed["fields"], expected_metadata["fields"],
                    "Describe columns for {case_id}"
                );
                assert_eq!(
                    observed["formats"], expected_metadata["formats"],
                    "Describe formats for {case_id}"
                );
                assert_eq!(
                    observed["param_count"], expected_metadata["parameter_count"],
                    "Describe parameter count for {case_id}"
                );
                assert_eq!(
                    observed["params"], expected_metadata["parameter_oids"],
                    "Describe parameter OIDs for {case_id}"
                );
                assert!(
                    pg_dialect_07_origins_match(observed, expected_relation_oid, has_base_column),
                    "Describe source-column origins for {case_id}"
                );
            }
            let reference_metadata = &reference_describe[0]["observation"];
            for description in &local_describe {
                let observed = &description["observation"];
                for key in ["fields", "formats", "param_count", "params"] {
                    assert_eq!(
                        observed[key], reference_metadata[key],
                        "Aster/PG Describe {key} for {case_id}"
                    );
                }
            }
            metadata_origin_ids.insert(case_id.to_string());
            if expected_metadata["parameter_count"] == 1 {
                explicit_parameter_ids.insert(case_id.to_string());
            }

            let simple_id = format!("{case_id}_simple_query_gate");
            let simple = pg_dialect_records(&aster, &simple_id, "aster");
            assert_eq!(
                simple.len(),
                2,
                "Simple Query gate on both endpoints for {case_id}"
            );
            let execute_id = format!("{case_id}_execute_gate");
            let execute = pg_dialect_records(&aster, &execute_id, "aster");
            assert_eq!(
                execute.len(),
                2,
                "Extended Execute gate on both endpoints for {case_id}"
            );
            let expected_simple_sql = original_sql.replace("$1", "31");
            let expected_arguments = &case["execution_input"]["arguments"];
            for record in &simple {
                assert_eq!(record["input"]["phase"], "PQexec");
                assert_eq!(record["input"]["sql"], expected_simple_sql);
            }
            let mut simple_endpoints = HashSet::new();
            for record in &simple {
                assert_eq!(record["observation"]["status"], 7);
                assert_eq!(record["observation"]["state"], "0A000");
                assert_eq!(record["observation"]["transaction_after"], "I");
                simple_endpoints.insert(record["observation"]["endpoint"].as_str().unwrap());
            }
            assert_eq!(simple_endpoints, HashSet::from(["aster", "aster_b"]));
            let mut execute_endpoints = HashSet::new();
            for record in &execute {
                assert_eq!(record["input"]["phase"], "PQexecPrepared");
                assert_eq!(
                    record["input"]["parameter_oids"],
                    case["execution_input"]["parameter_oids"]
                );
                assert_eq!(record["input"]["arguments"], *expected_arguments);
                assert_eq!(
                    record["input"]["parameter_formats"],
                    case["execution_input"]["parameter_formats"]
                );
                assert_eq!(
                    record["input"]["result_format"],
                    case["execution_input"]["result_format"]
                );
                assert_eq!(record["observation"]["status"], 7);
                assert_eq!(record["observation"]["state"], "0A000");
                assert_eq!(record["observation"]["transaction_after"], "I");
                execute_endpoints.insert(record["observation"]["endpoint"].as_str().unwrap());
            }
            assert_eq!(execute_endpoints, HashSet::from(["aster", "aster_b"]));
            simple_gate_ids.insert(case_id.to_string());
            execute_gate_ids.insert(case_id.to_string());

            let reference_close = pg_dialect_records(
                &reference,
                &format!("{case_id}_reference_close"),
                "reference",
            );
            let local_close =
                pg_dialect_records(&aster, &format!("{case_id}_aster_close"), "aster");
            assert_eq!(
                reference_close.len(),
                1,
                "reference prepared statement close for {case_id}"
            );
            assert_eq!(reference_close[0]["observation"]["status"], 1);
            assert_eq!(
                local_close.len(),
                2,
                "Aster prepared statement closes for {case_id}"
            );
            assert!(
                local_close
                    .iter()
                    .all(|record| record["observation"]["status"] == 1)
            );

            let state_phases = [
                (format!("{case_id}_aster_state_before"), "aster", 1),
                (format!("{case_id}_reference_state_before"), "reference", 1),
                (
                    format!("{case_id}_aster_state_after_prepare_describe"),
                    "aster",
                    1,
                ),
                (
                    format!("{case_id}_reference_state_after_prepare_describe"),
                    "reference",
                    1,
                ),
                (
                    format!("{case_id}_aster_state_after_simple_query_gate"),
                    "aster",
                    2,
                ),
                (
                    format!("{case_id}_aster_state_after_execute_gate"),
                    "aster",
                    2,
                ),
                (format!("{case_id}_aster_state_after"), "aster", 1),
                (format!("{case_id}_reference_state_after"), "reference", 1),
            ];
            for (state_id, side, expected_count) in state_phases {
                let records = if side == "aster" {
                    pg_dialect_records(&aster, &state_id, side)
                } else {
                    pg_dialect_records(&reference, &state_id, side)
                };
                assert_eq!(records.len(), expected_count, "state snapshots {state_id}");
                assert!(
                    records.iter().all(|record| state_is_31(record)),
                    "row state changed in {state_id}"
                );
            }
            valid_parse_describe_ids.insert(case_id.to_string());
        } else {
            assert_eq!(reference_parse[0]["observation"]["status"], 7);
            assert_eq!(reference_parse[0]["observation"]["state"], "42601");
            assert_eq!(reference_parse[0]["observation"]["transaction_after"], "I");
            let reference_position: i64 = reference_parse[0]["observation"]["position"]
                .as_str()
                .expect("PG18 parse position")
                .parse()
                .expect("numeric PG18 parse position");
            let mapping_delta =
                reference_sql.chars().count() as i64 - original_sql.chars().count() as i64;
            let expected_local_position = (reference_position - mapping_delta).to_string();
            for record in &local_parse {
                assert_eq!(record["observation"]["status"], 7);
                assert_eq!(record["observation"]["state"], "42601");
                assert_eq!(record["observation"]["position"], expected_local_position);
                assert_eq!(record["observation"]["transaction_after"], "I");
            }
            negative_parse_ids.insert(case_id.to_string());

            for (state_id, side) in [
                (format!("{case_id}_aster_state_before"), "aster"),
                (format!("{case_id}_reference_state_before"), "reference"),
                (format!("{case_id}_aster_state_after"), "aster"),
                (format!("{case_id}_reference_state_after"), "reference"),
            ] {
                let records = if side == "aster" {
                    pg_dialect_records(&aster, &state_id, side)
                } else {
                    pg_dialect_records(&reference, &state_id, side)
                };
                assert_eq!(records.len(), 1, "state snapshot {state_id}");
                assert!(state_is_31(records[0]), "row state changed in {state_id}");
            }
        }

        let recovery_suffixes: Vec<String> = if valid {
            vec![
                format!("{case_id}_recovery"),
                format!("{case_id}_simple_query_gate_recovery"),
                format!("{case_id}_execute_gate_recovery"),
            ]
        } else {
            vec![format!("{case_id}_recovery")]
        };
        let mut recovery_count = 0;
        for suffix in recovery_suffixes {
            let aster_recoveries = pg_dialect_records(&aster, &suffix, "aster");
            let reference_recoveries = pg_dialect_records(&reference, &suffix, "reference");
            let expected_count = if valid {
                2
            } else if suffix.ends_with("_recovery") {
                2
            } else {
                0
            };
            assert_eq!(
                aster_recoveries.len(),
                expected_count,
                "Aster recovery records for {suffix}"
            );
            if !valid && suffix == format!("{case_id}_recovery") {
                assert_eq!(
                    reference_recoveries.len(),
                    1,
                    "PG18 recovery after parse error for {case_id}"
                );
            } else {
                assert!(
                    reference_recoveries.is_empty(),
                    "unexpected PG18 recovery record for {suffix}"
                );
            }
            assert!(
                aster_recoveries
                    .iter()
                    .all(|record| recovery_is_healthy(record))
            );
            assert!(
                reference_recoveries
                    .iter()
                    .all(|record| recovery_is_healthy(record))
            );
            recovery_count += aster_recoveries.len() + reference_recoveries.len();
        }
        let order_recovery = pg_dialect_records(
            &aster,
            &format!("{case_id}_endpoint_order_recovery"),
            "aster",
        );
        assert_eq!(order_recovery.len(), 1);
        assert!(recovery_is_healthy(order_recovery[0]));
        recovery_count += order_recovery.len();

        let semantic_local_execute: Vec<&serde_json::Value> =
            pg_dialect_records(&aster, &format!("{case_id}_execute_gate"), "aster")
                .into_iter()
                .filter(|record| record["observation"]["status"] == 2)
                .collect();
        let semantic_reference_execute: Vec<&serde_json::Value> = reference
            .iter()
            .filter(|record| {
                record["case_id"] == case_id
                    && record["input"]["phase"] == "PQexecPrepared"
                    && record["observation"]["status"] == 2
            })
            .collect();
        if !semantic_local_execute.is_empty()
            && !semantic_reference_execute.is_empty()
            && semantic_local_execute.iter().all(|local| {
                semantic_reference_execute.iter().any(|reference| {
                    local["observation"]["fields"] == reference["observation"]["fields"]
                        && local["observation"]["rows"] == reference["observation"]["rows"]
                        && local["observation"]["command_tag"]
                            == reference["observation"]["command_tag"]
                })
            })
        {
            full_dml_semantic_success_ids.insert(case_id.to_string());
        }

        case_audit.push(serde_json::json!({
            "case_id": case_id,
            "kind": if valid { "valid" } else { "invalid" },
            "prepare_describe": if valid { "success" } else { "not_applicable_parse_reject" },
            "source_position": if valid { "not_applicable" } else { "PG18_position_mapped_to_both_Aster_endpoints" },
            "simple_query": if valid { "0A000_pre_write_gate_on_A_and_B" } else { "not_applicable" },
            "extended_execute": if valid { "0A000_pre_write_gate_on_A_and_B" } else { "not_applicable" },
            "metadata": if valid { "fields_formats_parameter_oids_and_source_origins_verified" } else { "not_applicable_parse_reject" },
            "side_effect_rows_preserved": true,
            "recoveries": recovery_count,
            "postgresql_reference_rejection": mysql_reference[0]["observation"]["error_code"] == 1064,
            "mysql_local_rejection_recovery_and_legacy_prepare": true,
            "full_dml_semantic_success": full_dml_semantic_success_ids.contains(case_id),
            "effective": true
        }));
    }

    assert_eq!(unique_ids.len(), cases.len());
    let valid_case_count = cases.iter().filter(|case| case["kind"] == "valid").count();
    assert_eq!(valid_parse_describe_ids.len(), valid_case_count);
    assert_eq!(metadata_origin_ids.len(), valid_case_count);
    assert_eq!(negative_parse_ids.len() + valid_case_count, cases.len());
    assert_eq!(simple_gate_ids.len(), valid_case_count);
    assert_eq!(execute_gate_ids.len(), valid_case_count);
    assert_eq!(mysql_rejection_ids.len(), cases.len());
    assert_eq!(explicit_parameter_ids.len(), 1);

    let effective_ids: Vec<String> = case_audit
        .iter()
        .filter(|case| case["effective"] == true)
        .map(|case| case["case_id"].as_str().unwrap().to_string())
        .collect();
    let semantic_ids: Vec<String> = full_dml_semantic_success_ids.into_iter().collect();
    assert_eq!(
        summary["syntax_eligible"].as_u64(),
        Some(effective_ids.len() as u64)
    );
    assert_eq!(
        summary["reference_syntax_cases"].as_u64(),
        Some(valid_case_count as u64)
    );
    assert_eq!(
        summary["reference_describe_cases"].as_u64(),
        Some(valid_case_count as u64)
    );
    assert_eq!(
        summary["local_prepare_describe_cases"].as_u64(),
        Some(valid_case_count as u64)
    );
    assert_eq!(
        summary["local_simple_query_gate_cases"].as_u64(),
        Some(valid_case_count as u64)
    );
    assert_eq!(
        summary["local_execute_gate_cases"].as_u64(),
        Some(valid_case_count as u64)
    );
    assert_eq!(
        summary["mysql_rejection_cases"].as_u64(),
        Some(cases.len() as u64)
    );

    summary["unique_effective"] = serde_json::json!(effective_ids.len());
    summary["effective_case_ids"] = serde_json::json!(effective_ids);
    summary["valid_prepare_describe_cases"] = serde_json::json!(valid_parse_describe_ids.len());
    summary["syntax_negative_parse_cases"] = serde_json::json!(negative_parse_ids.len());
    summary["metadata_origin_verified_cases"] = serde_json::json!(metadata_origin_ids.len());
    summary["explicit_parameter_metadata_cases"] = serde_json::json!(explicit_parameter_ids.len());
    summary["mysql_local_bypass_recovery_cases"] = serde_json::json!(mysql_by_case.len());
    summary["case_audit"] = serde_json::Value::Array(case_audit);
    summary["full_dml_semantic_successes"] = serde_json::json!(semantic_ids.len());
    summary["full_dml_semantic_success_case_ids"] = serde_json::json!(semantic_ids);
    summary["dml_semantic_scope"] = serde_json::json!(
        "not executed: the three registered valid cases have only archived Aster PQexecPrepared 0A000 gates; no paired successful PostgreSQL/Aster DML result exists"
    );
    summary["cleanup_ok"] = serde_json::json!(
        ref_cleanup["cleanup_ok"] == true
            && rust_cleanup["database_dropped"] == true
            && rust_cleanup["postgres_port_closed"] == true
            && rust_cleanup["mysql_port_closed"] == true
    );
    assert_eq!(summary["unique_effective"], cases.len() as u64);
    assert_eq!(
        summary["valid_prepare_describe_cases"],
        valid_case_count as u64
    );
    assert_eq!(
        summary["syntax_negative_parse_cases"],
        negative_parse_ids.len() as u64
    );
    assert_eq!(summary["full_dml_semantic_successes"], 0);
    assert_eq!(summary["cleanup_ok"], true);
    std::fs::write(
        &summary_path,
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .unwrap();
    summary
}

fn pg_dialect_libpq(task: u8) {
    use std::io::BufRead;
    use std::process::Stdio;
    assert!(std::env::var_os("PG18_REFERENCE_DSN").is_some());
    assert!(std::env::var_os("PG_CORE_REFERENCE_BUILD_FILE").is_some());
    assert!(std::env::var_os("MYSQL_REFERENCE_DSN").is_some());
    if matches!(task, 6 | 7 | 8 | 10) {
        assert!(std::env::var_os("MYSQL_REFERENCE_BUILD_FILE").is_some());
    }
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!(
        "pg_dialect_{task:02}_{}_{}",
        std::process::id(),
        address.port()
    );
    let run = format!("{}-{}", std::process::id(), address.port());
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../target/pg-dialect-{task:02}-evidence"))
        .join(run);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG_DIALECT_EVIDENCE_DIR={}", evidence.display());
    let executable = std::env::current_exe().unwrap();
    let build = serde_json::json!({"path": executable, "profile": "cargo-test-default-features"});
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup_guard = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let other_dropped = task != 14
            || native
                .execute(&format!("DROP DATABASE {database}_other"))
                .is_ok();
        let cleanup = serde_json::json!({"database_dropped": dropped, "other_database_dropped": other_dropped,
            "postgres_port_closed": TcpStream::connect(address).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), cleanup.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    if task == 6 {
        native
            .execute(&format!(
                "CREATE TABLE {database}.dialect_06_baseline_t (id INT)"
            ))
            .unwrap();
        native
            .execute(&format!(
                "CREATE TABLE {database}.dialect_06_baseline_s (id INT)"
            ))
            .unwrap();
        native
            .execute(&format!(
                "INSERT INTO {database}.dialect_06_baseline_t VALUES (31)"
            ))
            .unwrap();
        native
            .execute(&format!(
                "INSERT INTO {database}.dialect_06_baseline_s VALUES (31)"
            ))
            .unwrap();
    }
    if task == 7 {
        native
            .execute(&format!(
                "CREATE TABLE {database}.t (id INT NOT NULL PRIMARY KEY)"
            ))
            .unwrap();
        native
            .execute(&format!("INSERT INTO {database}.t VALUES (31)"))
            .unwrap();
    }
    if task == 8 {
        native
            .execute(&format!(
                "CREATE TABLE {database}.t (id INT NOT NULL PRIMARY KEY, v VARCHAR(64))"
            ))
            .unwrap();
        native
            .execute(&format!("INSERT INTO {database}.t VALUES (31, 'before')"))
            .unwrap();
    }
    if task == 14 {
        native
            .execute(&format!("CREATE DATABASE {database}_other"))
            .unwrap();
    }
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    if matches!(task, 19 | 20 | 21) {
        mysql_query(&mut mysql, &format!("USE {database}"));
        mysql_query(&mut mysql, "CREATE TABLE t(v INT)");
        mysql_query(&mut mysql, "INSERT INTO t VALUES(9)");
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_dialect_libpq.py"
            ))
            .args([
                task.to_string(),
                address.port().to_string(),
                database.clone(),
            ])
            .env("PG_DIALECT_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    fn column_type(column: &[u8]) -> u8 {
        let mut offset = 0;
        for _ in 0..6 {
            let length = usize::from(column[offset]);
            assert!(length < 251);
            offset += length + 1;
        }
        assert_eq!(column[offset], 12);
        column[offset + 7]
    }
    let checkpoint = |socket: &mut TcpStream, phase: &str| {
        if task == 23 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            let case_id = phase.strip_prefix("PG_DIALECT_CHECKPOINT ").unwrap();
            let registry: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(evidence.join("cases.json")).unwrap(),
            )
            .unwrap();
            let sql = registry
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["case_id"] == case_id)
                .unwrap()["sql"]
                .as_str()
                .unwrap();
            if case_id == "duplicate" {
                // Preserve the existing MySQL extension independently from PG's
                // duplicate-name error; do not change shared MySQL semantics.
                let values = mysql_query(socket, sql);
                assert_eq!(values, vec![vec![Some(b"2".to_vec())]]);
                std::fs::write(
                    evidence.join("mysql-duplicate-baseline.json"),
                    serde_json::json!({"sql":sql,"rows":values}).to_string(),
                )
                .unwrap();
            } else {
                let mut request = vec![3];
                request.extend_from_slice(sql.as_bytes());
                mysql_packet(socket, 0, &request);
                let response = mysql_read(socket);
                assert_eq!(
                    response[0], 0xff,
                    "MySQL existing rejection baseline: {sql}"
                );
                let expected = (1064, b"42000".as_slice());
                assert_eq!(
                    u16::from_le_bytes(response[1..3].try_into().unwrap()),
                    expected.0,
                    "{sql}"
                );
                assert_eq!(&response[4..9], expected.1, "{sql}");
                let mut out = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(evidence.join("mysql-diagnostics.jsonl"))
                    .unwrap();
                writeln!(out, "{}", serde_json::json!({"case_id":case_id,"sql":sql,"packet":response,"error_code":expected.0,"sqlstate":String::from_utf8_lossy(expected.1)})).unwrap();
            }
            assert_eq!(
                mysql_query(socket, "WITH c AS (SELECT 1 AS v) SELECT v FROM c"),
                vec![vec![Some(b"1".to_vec())]]
            );
        }
        if matches!(task, 22 | 23) && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            let sql = format!("SELECT v FROM {database}.t");
            let values = mysql_query(socket, &sql);
            assert_eq!(values, vec![vec![Some(b"9".to_vec())]]);
            let mut request = vec![0x16];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let prepared = mysql_read(socket);
            assert_eq!(prepared[0], 0);
            assert_eq!(u16::from_le_bytes(prepared[5..7].try_into().unwrap()), 1);
            assert_eq!(u16::from_le_bytes(prepared[7..9].try_into().unwrap()), 0);
            let column = mysql_read(socket);
            assert_eq!(column_type(&column), 3);
            assert_eq!(mysql_read(socket)[0], 0xfe);
            let mut close = vec![0x19];
            close.extend_from_slice(&prepared[1..5]);
            mysql_packet(socket, 0, &close);
            let mut negative = vec![3];
            negative.extend_from_slice(b"SET search_path TO public");
            mysql_packet(socket, 0, &negative);
            let rejected = mysql_read(socket);
            assert_eq!(rejected[0], 0xff);
            assert_eq!(u16::from_le_bytes(rejected[1..3].try_into().unwrap()), 1064);
            assert_eq!(&rejected[4..9], b"42000");
            assert_eq!(mysql_query(socket, &sql), values);
            let mut output = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-path.jsonl"))
                .unwrap();
            writeln!(output, "{}", serde_json::json!({"case_id":phase.strip_prefix("PG_DIALECT_CHECKPOINT ").unwrap(),"sql":sql,"rows":values,"native_type":3,"prepared":true,"statement_closed":true,"pg_only_sql":"SET search_path TO public","pg_only_error":rejected})).unwrap();
        }
        if task == 12 {
            use std::io::Write;
            mysql_query(socket, "SET time_zone='+00:00'");
            assert_eq!(
                mysql_query(socket, "SELECT @@time_zone"),
                vec![vec![Some(b"+00:00".to_vec())]]
            );
            let mut record = serde_json::json!({"phase":phase});
            if let Some(case) = phase.strip_prefix("PG_DIALECT_CHECKPOINT ") {
                let registry: serde_json::Value = serde_json::from_str(
                    &std::fs::read_to_string(evidence.join("cases.json")).unwrap(),
                )
                .unwrap();
                let original = registry
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["case_id"] == case)
                    .unwrap()["sql"]
                    .as_str()
                    .unwrap();
                let sql = original
                    .replace("public.t", &format!("{database}.t"))
                    .replace("$1", "7")
                    .replace("$2", "9");
                record["case_id"] = serde_json::json!(case);
                record["sql"] = serde_json::json!(sql);
                if matches!(case, "grouped" | "subquery" | "protected") {
                    let values = mysql_query(socket, &sql);
                    let expected = if case == "protected" {
                        b"(1,2)".to_vec()
                    } else {
                        b"1".to_vec()
                    };
                    assert_eq!(values, vec![vec![Some(expected)]]);
                    record["rows"] = serde_json::json!(values);
                } else {
                    let mut request = vec![3];
                    request.extend_from_slice(sql.as_bytes());
                    mysql_packet(socket, 0, &request);
                    let error = mysql_read(socket);
                    assert_eq!(error[0], 0xff);
                    let code = u16::from_le_bytes(error[1..3].try_into().unwrap());
                    let expected = if matches!(case, "missing_close" | "relation_group") {
                        1064
                    } else {
                        1105
                    };
                    assert_eq!(code, expected, "MySQL existing row/scalar boundary {case}");
                    assert_eq!(
                        &error[4..9],
                        if expected == 1064 { b"42000" } else { b"HY000" }
                    );
                    record["error_code"] = serde_json::json!(code);
                    record["state"] = serde_json::json!(String::from_utf8_lossy(&error[4..9]));
                    record["packet"] = serde_json::json!(error);
                }
                record["recovery"] = serde_json::json!(mysql_query(socket, "SELECT 1"));
            }
            let mut output = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-grouping-baseline.jsonl"))
                .unwrap();
            writeln!(output, "{record}").unwrap();
        }
        if task == 10 {
            use std::io::Write;

            mysql_query(socket, "SET SESSION sql_mode=''");
            mysql_query(socket, "SET NAMES utf8mb4 COLLATE utf8mb4_general_ci");
            mysql_query(socket, "SET time_zone='+00:00'");
            let sql = if let Some(case_id) = phase.strip_prefix("PG_DIALECT_CHECKPOINT ") {
                let cases: serde_json::Value = serde_json::from_str(
                    &std::fs::read_to_string(evidence.join("cases.json")).unwrap(),
                )
                .unwrap();
                Some(
                    cases
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|case| case["case_id"] == case_id)
                        .unwrap_or_else(|| panic!("unregistered MySQL checkpoint: {case_id}"))["sql"]
                        .as_str()
                        .expect("original PostgreSQL SQL in task case registry")
                        .to_owned(),
                )
            } else {
                None
            };
            let before = mysql_query(socket, "SELECT 1");
            assert_eq!(before, vec![vec![Some(b"1".to_vec())]]);
            let isolation_sql = format!("SELECT id FROM {database}.dialect_isolation");
            let isolation_before = mysql_query(socket, &isolation_sql);
            assert_eq!(isolation_before, vec![vec![Some(b"31".to_vec())]]);
            if phase == "before" {
                let mut prepare = vec![0x16];
                prepare.extend_from_slice(b"SELECT JSON_ARRAY(1,2)");
                mysql_packet(socket, 0, &prepare);
                let prepared = mysql_read(socket);
                assert_eq!(prepared[0], 0, "MySQL JSON_ARRAY prepare control");
                let columns = u16::from_le_bytes(prepared[5..7].try_into().unwrap());
                let parameters = u16::from_le_bytes(prepared[7..9].try_into().unwrap());
                assert_eq!((columns, parameters), (1, 0));
                let column = mysql_read(socket);
                let local_type = column_type(&column);
                assert_eq!(
                    local_type, 253,
                    "freeze local MySQL JSON_ARRAY metadata baseline"
                );
                assert_eq!(mysql_read(socket)[0], 0xfe);
                let mut close = vec![0x19];
                close.extend_from_slice(&prepared[1..5]);
                mysql_packet(socket, 0, &close);
                let mut prepare_isolation = vec![0x16];
                prepare_isolation.extend_from_slice(isolation_sql.as_bytes());
                mysql_packet(socket, 0, &prepare_isolation);
                let prepared_isolation = mysql_read(socket);
                assert_eq!(prepared_isolation[0], 0);
                assert_eq!(
                    (
                        u16::from_le_bytes(prepared_isolation[5..7].try_into().unwrap()),
                        u16::from_le_bytes(prepared_isolation[7..9].try_into().unwrap())
                    ),
                    (1, 0)
                );
                let isolation_column = mysql_read(socket);
                let isolation_type = column_type(&isolation_column);
                assert_eq!(isolation_type, 3, "freeze local INT column type");
                assert_eq!(mysql_read(socket)[0], 0xfe);
                let mut close_isolation = vec![0x19];
                close_isolation.extend_from_slice(&prepared_isolation[1..5]);
                mysql_packet(socket, 0, &close_isolation);
                assert_eq!(mysql_query(socket, "SELECT 1"), before);
                std::fs::write(
                    evidence.join("mysql-local-prepare.json"),
                    serde_json::json!({
                        "sql": "SELECT JSON_ARRAY(1,2)",
                        "prepared": true,
                        "columns": columns,
                        "parameters": parameters,
                        "mysql_type": local_type,
                        "isolation_column_type": isolation_type,
                        "statement_closed": true
                    })
                    .to_string(),
                )
                .unwrap();
            }
            if let Some(case_id) = phase.strip_prefix("PG_DIALECT_CHECKPOINT ") {
                let mut request = vec![3];
                request.extend_from_slice(sql.as_deref().unwrap().as_bytes());
                mysql_packet(socket, 0, &request);
                let response = mysql_read(socket);
                assert_eq!(response[0], 0xff, "MySQL accepted PostgreSQL ARRAY input");
                let error_code = u16::from_le_bytes(response[1..3].try_into().unwrap());
                let sqlstate = String::from_utf8_lossy(&response[4..9]).to_string();
                assert_eq!(error_code, 1064);
                assert_eq!(sqlstate, "42000");
                let control = mysql_query(socket, "SELECT JSON_ARRAY(1,2)");
                assert_eq!(control, vec![vec![Some(b"[1, 2]".to_vec())]]);
                let isolation_after = mysql_query(socket, &isolation_sql);
                assert_eq!(
                    isolation_after, isolation_before,
                    "rejected input changed the MySQL fixture"
                );
                let recovery = mysql_query(socket, "SELECT 1");
                assert_eq!(
                    recovery, before,
                    "MySQL did not recover on the same connection"
                );
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(evidence.join("mysql-local.jsonl"))
                    .unwrap();
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({
                        "case_id": case_id,
                        "phase": phase,
                        "postgresql_sql": sql,
                        "mysql_error_code": error_code,
                        "mysql_sqlstate": sqlstate,
                        "before": before,
                        "isolation_before": isolation_before,
                        "isolation_after": isolation_after,
                        "json_array_control": control,
                        "recovery": recovery,
                        "sql_mode": "",
                        "character_set": "utf8mb4",
                        "collation": "utf8mb4_general_ci",
                        "time_zone": "+00:00",
                        "packet": response
                    })
                )
                .unwrap();
            } else {
                assert_eq!(mysql_query(socket, "SELECT 1"), before);
                assert_eq!(mysql_query(socket, &isolation_sql), isolation_before);
            }
        }
        if task == 7 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            use std::io::Write;

            let case_id = phase
                .strip_prefix("PG_DIALECT_CHECKPOINT ")
                .expect("checkpoint prefix");
            let cases: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(evidence.join("cases.json")).unwrap(),
            )
            .unwrap();
            let sql =
                cases
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|case| case["case_id"] == case_id)
                    .unwrap_or_else(|| panic!("unregistered MySQL checkpoint: {case_id}"))["input"]
                    ["sql"]
                    .as_str()
                    .expect("original SQL in task case registry")
                    .to_owned();
            let mysql_sql = sql.replace("public.t", "t").replace("$1", "31");
            mysql_query(socket, &format!("USE {database}"));
            let before = mysql_query(socket, "SELECT id FROM t ORDER BY id");
            assert_eq!(before, vec![vec![Some(b"31".to_vec())]]);

            let legal = "INSERT INTO t(id) VALUES (31) ON DUPLICATE KEY UPDATE id=VALUES(id)";
            let mut prepare = vec![0x16];
            prepare.extend_from_slice(legal.as_bytes());
            mysql_packet(socket, 0, &prepare);
            let prepared = mysql_read(socket);
            assert_eq!(prepared[0], 0, "MySQL ON DUPLICATE prepare baseline");
            assert!(prepared.len() >= 9);
            assert_eq!(u16::from_le_bytes(prepared[5..7].try_into().unwrap()), 0);
            assert_eq!(u16::from_le_bytes(prepared[7..9].try_into().unwrap()), 0);
            let mut close = vec![0x19];
            close.extend_from_slice(&prepared[1..5]);
            mysql_packet(socket, 0, &close);

            let mut request = vec![3];
            request.extend_from_slice(mysql_sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(response[0], 0xff, "MySQL accepted PostgreSQL ON CONFLICT");
            let error_code = u16::from_le_bytes(response[1..3].try_into().unwrap());
            let sqlstate = String::from_utf8_lossy(&response[4..9]).to_string();
            assert_eq!(error_code, 1064);
            assert_eq!(sqlstate, "42000");
            let after = mysql_query(socket, "SELECT id FROM t ORDER BY id");
            assert_eq!(after, before, "rejected MySQL input changed the row");
            let recovery = mysql_query(socket, "SELECT 1");
            assert_eq!(
                recovery,
                vec![vec![Some(b"1".to_vec())]],
                "MySQL connection did not recover after the syntax error"
            );
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-local.jsonl"))
                .unwrap();
            writeln!(
                file,
                "{}",
                serde_json::json!({
                    "case_id": case_id,
                    "phase": phase,
                    "postgresql_sql": sql,
                    "mysql_sql": mysql_sql,
                    "mysql_error_code": error_code,
                    "mysql_sqlstate": sqlstate,
                    "before": before,
                    "after": after,
                    "recovery": recovery,
                    "mysql_on_duplicate_prepared": true,
                    "mysql_on_duplicate_prepare_packet": prepared,
                    "mysql_on_duplicate_prepare_statement_id": prepared[1..5].to_vec(),
                    "mysql_on_duplicate_prepare_columns": u16::from_le_bytes(prepared[5..7].try_into().unwrap()),
                    "mysql_on_duplicate_prepare_parameters": u16::from_le_bytes(prepared[7..9].try_into().unwrap()),
                    "mysql_on_duplicate_statement_closed": true,
                    "packet": response
                })
            )
            .unwrap();
        }
        if task == 8 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            use std::io::Write;

            let case_id = phase
                .strip_prefix("PG_DIALECT_CHECKPOINT ")
                .expect("checkpoint prefix");
            let cases: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(evidence.join("cases.json")).unwrap(),
            )
            .unwrap();
            let sql = cases
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["case_id"] == case_id)
                .unwrap_or_else(|| panic!("unregistered MySQL checkpoint: {case_id}"))["sql"]
                .as_str()
                .expect("original SQL in task case registry")
                .to_owned();
            mysql_query(socket, &format!("USE {database}"));
            let before = mysql_query(socket, "SELECT id, v FROM t ORDER BY id");
            assert_eq!(
                before,
                vec![vec![Some(b"31".to_vec()), Some(b"before".to_vec())]]
            );

            let legal =
                "INSERT INTO t(id,v) VALUES (31,'before') ON DUPLICATE KEY UPDATE v=VALUES(v)";
            let mut prepare = vec![0x16];
            prepare.extend_from_slice(legal.as_bytes());
            mysql_packet(socket, 0, &prepare);
            let prepared = mysql_read(socket);
            assert_eq!(prepared[0], 0, "MySQL ON DUPLICATE prepare baseline");
            assert!(prepared.len() >= 9);
            assert_eq!(u16::from_le_bytes(prepared[5..7].try_into().unwrap()), 0);
            assert_eq!(u16::from_le_bytes(prepared[7..9].try_into().unwrap()), 0);
            let mut close = vec![0x19];
            close.extend_from_slice(&prepared[1..5]);
            mysql_packet(socket, 0, &close);

            let mysql_sql = sql
                .replace("public.t", "t")
                .replace("$1", "31")
                .replace("$2", "'after'");
            let mut request = vec![3];
            request.extend_from_slice(mysql_sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(response[0], 0xff, "MySQL accepted PostgreSQL ON CONFLICT");
            let error_code = u16::from_le_bytes(response[1..3].try_into().unwrap());
            let sqlstate = String::from_utf8_lossy(&response[4..9]).to_string();
            assert_eq!(error_code, 1064);
            assert_eq!(sqlstate, "42000");
            let after = mysql_query(socket, "SELECT id, v FROM t ORDER BY id");
            assert_eq!(after, before, "rejected MySQL input changed the row");
            let recovery = mysql_query(socket, "SELECT 1");
            assert_eq!(recovery, vec![vec![Some(b"1".to_vec())]]);
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-local.jsonl"))
                .unwrap();
            writeln!(
                file,
                "{}",
                serde_json::json!({
                    "case_id": case_id,
                    "postgresql_sql": sql,
                    "mysql_sql": mysql_sql,
                    "error_code": error_code,
                    "sqlstate": sqlstate,
                    "before": before,
                    "after": after,
                    "recovery": recovery,
                    "mysql_on_duplicate_prepared": true,
                    "mysql_on_duplicate_prepare_statement_id": prepared[1..5].to_vec(),
                    "mysql_on_duplicate_prepare_columns": u16::from_le_bytes(prepared[5..7].try_into().unwrap()),
                    "mysql_on_duplicate_prepare_parameters": u16::from_le_bytes(prepared[7..9].try_into().unwrap()),
                    "mysql_on_duplicate_statement_closed": true,
                    "packet": response
                })
            )
            .unwrap();
        }
        if task == 5 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            mysql_query(socket, &format!("USE {database}"));
            assert_eq!(
                mysql_query(socket, "SELECT id, v FROM t ORDER BY id"),
                vec![
                    vec![Some(b"1".to_vec()), Some(b"one".to_vec())],
                    vec![Some(b"2".to_vec()), Some(b"two".to_vec())]
                ],
                "UPDATE RETURNING Prepare/Describe must not modify rows"
            );
            let sql = "UPDATE t AS a SET id=3 FROM s AS b WHERE a.id=b.id RETURNING b.id";
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(
                response[0], 0xff,
                "MySQL must reject PostgreSQL UPDATE FROM"
            );
            assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1064);
            assert_eq!(&response[4..9], b"42000");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-update-from.jsonl"))
                .unwrap();
            use std::io::Write;
            writeln!(file, "{}", serde_json::json!({"phase":phase,"sql":sql,"error_code":1064,"sqlstate":"42000","packet":response})).unwrap();
        }
        if task == 6 {
            mysql_query(socket, &format!("USE {database}"));
            assert_eq!(
                mysql_query(socket, "SELECT id FROM dialect_06_baseline_t ORDER BY id"),
                vec![vec![Some(b"31".to_vec())]],
                "the same MySQL connection lost its own table state"
            );
            mysql_query(socket, "DELETE FROM dialect_06_baseline_t WHERE id=999");
            assert_eq!(
                mysql_query(socket, "SELECT id FROM dialect_06_baseline_t ORDER BY id"),
                vec![vec![Some(b"31".to_vec())]],
                "MySQL control DML changed its fixture"
            );
            if phase == "before" {
                let sql = "DELETE FROM dialect_06_baseline_t WHERE id=31 RETURNING id";
                let mut request = vec![0x16]; // COM_STMT_PREPARE; do not execute the DML.
                request.extend_from_slice(sql.as_bytes());
                mysql_packet(socket, 0, &request);
                let response = mysql_read(socket);
                let accepted = response.first() == Some(&0);
                if accepted {
                    assert!(response.len() >= 9);
                    let columns = u16::from_le_bytes(response[5..7].try_into().unwrap()) as usize;
                    let parameters =
                        u16::from_le_bytes(response[7..9].try_into().unwrap()) as usize;
                    for count in [parameters, columns] {
                        for _ in 0..count {
                            mysql_read(socket);
                        }
                        if count > 0 {
                            assert_eq!(mysql_read(socket).first(), Some(&0xfe));
                        }
                    }
                    let mut close = vec![0x19];
                    close.extend_from_slice(&response[1..5]);
                    mysql_packet(socket, 0, &close);
                }
                let baseline = serde_json::json!({
                    "phase": "before PG Parse",
                    "sql": sql,
                    "accepted": accepted,
                    "error_code": if response.first() == Some(&0xff) && response.len() >= 3 { Some(u16::from_le_bytes([response[1], response[2]])) } else { None },
                    "sqlstate": if response.first() == Some(&0xff) && response.len() >= 9 { Some(String::from_utf8_lossy(&response[4..9]).to_string()) } else { None },
                    "packet": response,
                    "executed": false
                });
                std::fs::write(
                    evidence.join("mysql-local-delete-baseline.json"),
                    baseline.to_string(),
                )
                .unwrap();
            }
        }
        if matches!(task, 19 | 20 | 21) && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            mysql_query(socket, &format!("USE {database}"));
            for (sql, expected) in [
                (
                    "WITH t AS (SELECT 1 AS v) SELECT t.v,q.v FROM t CROSS JOIN (WITH t AS (SELECT 2 AS v) SELECT v FROM t) q",
                    vec![Some(b"1".to_vec()), Some(b"2".to_vec())],
                ),
                (
                    "SELECT t.v,q.v FROM (WITH t AS (SELECT 2 AS v) SELECT v FROM t) q CROSS JOIN t",
                    vec![Some(b"9".to_vec()), Some(b"2".to_vec())],
                ),
                ("SELECT v FROM t", vec![Some(b"9".to_vec())]),
            ] {
                assert_eq!(mysql_query(socket, sql), vec![expected]);
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-ctes.jsonl"))
                .unwrap();
            writeln!(
                file,
                "{}",
                serde_json::json!({"phase":phase,"nested":[1,2],"released":[9,2],"statement":[9]})
            )
            .unwrap();
        }
        if task == 18 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            let table = format!("t18_{}_{}", std::process::id(), address.port());
            mysql_query(socket, &format!("USE {database}"));
            for (sql, value) in [
                (
                    format!("WITH {table} AS (SELECT 1 AS v) SELECT v FROM {table}"),
                    b"1".to_vec(),
                ),
                (
                    format!("WITH {table} AS (SELECT 1 AS v) SELECT v FROM {database}.{table}"),
                    b"9".to_vec(),
                ),
                (
                    "WITH a AS (SELECT 1 AS v), b AS (SELECT v FROM a) SELECT v FROM b".to_string(),
                    b"1".to_vec(),
                ),
                (
                    format!(
                        "WITH a AS (SELECT v FROM {table}), {table} AS (SELECT 2 AS v) SELECT v FROM a"
                    ),
                    b"9".to_vec(),
                ),
                (
                    format!("WITH {table} AS (SELECT v FROM {table}) SELECT v FROM {table}"),
                    b"9".to_vec(),
                ),
            ] {
                assert_eq!(mysql_query(socket, &sql), vec![vec![Some(value)]]);
            }
            let sql =
                "WITH a AS (SELECT v FROM absent18), absent18 AS (SELECT 2 AS v) SELECT v FROM a";
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(response[0], 0xff);
            assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1105);
            assert_eq!(&response[4..9], b"HY000");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-ctes.jsonl"))
                .unwrap();
            writeln!(file, "{}", serde_json::json!({"phase":phase,"successful_cte_values":[1,9,1,9,9],"forward_missing_code":1105,"packet":response})).unwrap();
        }
        if task == 17 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            use std::io::Write;
            mysql_query(socket, &format!("USE {database}"));
            let before = mysql_query(socket, "SELECT id,v FROM excluded");
            mysql_query(
                socket,
                "INSERT INTO excluded(id,v) VALUES(1,'before') ON DUPLICATE KEY UPDATE v=VALUES(v)",
            );
            assert_eq!(mysql_query(socket, "SELECT id,v FROM excluded"), before);
            let legal =
                "INSERT INTO excluded(id,v) VALUES(1,'before') ON DUPLICATE KEY UPDATE v=VALUES(v)";
            let mut prepare = vec![0x16];
            prepare.extend_from_slice(legal.as_bytes());
            mysql_packet(socket, 0, &prepare);
            let prepared = mysql_read(socket);
            assert_eq!(prepared[0], 0);
            assert_eq!(u16::from_le_bytes(prepared[7..9].try_into().unwrap()), 0);
            let mut close = vec![0x19];
            close.extend_from_slice(&prepared[1..5]);
            mysql_packet(socket, 0, &close);
            let sql = "INSERT INTO excluded(id,v) VALUES(1,'after') ON CONFLICT(id) DO UPDATE SET v=excluded.v";
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(response[0], 0xff);
            assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1064);
            assert_eq!(&response[4..9], b"42000");
            assert_eq!(mysql_query(socket, "SELECT id,v FROM excluded"), before);
            let mut out = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-excluded.jsonl"))
                .unwrap();
            writeln!(out,"{}",serde_json::json!({"phase":phase,"sql":sql,"error_code":1064,"sqlstate":"42000","rows":before,"prepared":true,"statement_closed":true})).unwrap();
        }
        if task == 16 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            let table = format!("{database}.t16_{}_{}", std::process::id(), address.port());
            assert_eq!(
                mysql_query(socket, &format!("SELECT a.id FROM {table} a")),
                vec![vec![Some(b"1".to_vec())]]
            );
            assert_eq!(
                mysql_query(
                    socket,
                    &format!("SELECT a.id,b.id FROM {table} a JOIN {table} b ON a.id=b.id")
                ),
                vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
            );
            for sql in [
                format!(
                    "SELECT t16_{}_{}.id FROM {table} a",
                    std::process::id(),
                    address.port()
                ),
                format!("SELECT a.missing FROM {table} a"),
            ] {
                let mut request = vec![3];
                request.extend_from_slice(sql.as_bytes());
                mysql_packet(socket, 0, &request);
                let response = mysql_read(socket);
                assert_eq!(response[0], 0xff);
                assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1054);
                assert_eq!(&response[4..9], b"42S22");
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(evidence.join("mysql-aliases.jsonl"))
                    .unwrap();
                writeln!(file,"{}",serde_json::json!({"phase":phase,"sql":sql,"packet":response,"error_code":1054,"sqlstate":"42S22","alias_value":1,"self_join":[1,1]})).unwrap();
            }
        }
        if task == 14 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            let table = format!("t14_{}_{}", std::process::id(), address.port());
            assert_eq!(
                mysql_query(socket, &format!("SELECT id FROM {database}.{table}")),
                vec![vec![Some(b"1".to_vec())]]
            );
            assert_eq!(
                mysql_query(socket, &format!("SELECT id FROM {database}_other.{table}")),
                vec![vec![Some(b"2".to_vec())]]
            );
            for sql in [
                format!("SELECT id FROM {database}.public.{table}"),
                format!("SELECT id FROM {database}.{table}.extra"),
            ] {
                let mut request = vec![3];
                request.extend_from_slice(sql.as_bytes());
                mysql_packet(socket, 0, &request);
                let response = mysql_read(socket);
                assert_eq!(response[0], 0xff);
                assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1064);
                assert_eq!(&response[4..9], b"42000");
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(evidence.join("mysql-relations.jsonl"))
                    .unwrap();
                writeln!(file,"{}",serde_json::json!({"phase":phase,"sql":sql,"error_code":1064,"sqlstate":"42000","packet":response,"current_value":1,"other_value":2})).unwrap();
            }
        }
        if matches!(task, 13 | 15) {
            mysql_query(socket, "SET SESSION sql_mode = ''");
            assert_eq!(
                mysql_query(socket, "SELECT \"Foo\""),
                vec![vec![Some(b"Foo".to_vec())]]
            );
            mysql_query(socket, "SET SESSION sql_mode = 'ANSI_QUOTES'");
            let mut request = vec![3];
            request.extend_from_slice(b"SELECT \"Foo\"");
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(response[0], 0xff);
            assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1054);
            assert_eq!(&response[4..9], b"42S22");
            mysql_query(socket, "SET SESSION sql_mode = ''");
            let mut output = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-identifier-isolation.jsonl"))
                .unwrap();
            writeln!(output,"{}",serde_json::json!({"phase":phase,"default_value":"Foo","ansi_error_code":1054,"ansi_sqlstate":"42S22"})).unwrap();
        }
        if task == 3 {
            for (mode, expected) in [
                ("", b"1".as_slice()),
                ("HIGH_NOT_PRECEDENCE", b"0".as_slice()),
            ] {
                mysql_query(socket, &format!("SET SESSION sql_mode = '{mode}'"));
                assert_eq!(
                    mysql_query(socket, "SELECT NOT 'Ab' LIKE 'x%'"),
                    vec![vec![Some(expected.to_vec())]]
                );
            }
            mysql_query(socket, "SET SESSION sql_mode = ''");
        }
        if task == 15 && phase.starts_with("PG_DIALECT_CHECKPOINT ") {
            mysql_query(socket, &format!("USE {database}"));
            for sql in [
                "SELECT id FROM foo",
                "SELECT id FROM Foo",
                "SELECT ID FROM foo",
            ] {
                assert_eq!(mysql_query(socket, sql), vec![vec![Some(b"1".to_vec())]]);
            }
            assert_eq!(
                mysql_query(socket, "SELECT \"Foo\""),
                vec![vec![Some(b"Foo".to_vec())]]
            );
        }
        if task == 26 {
            let sql = "SELECT ARRAY[$2::int4,$1::int4,$2::int4]";
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(socket, 0, &request);
            let response = mysql_read(socket);
            assert_eq!(response[0], 0xff);
            assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1064);
            assert_eq!(&response[4..9], b"42000");
            let mut output = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-parameter-isolation.jsonl"))
                .unwrap();
            writeln!(
                output,
                "{}",
                serde_json::json!({"phase":phase,"sql":sql,
                "code":1064,"sqlstate":"42000","packet":response})
            )
            .unwrap();
        }
        if task == 24 {
            let sql = "SELECT CAST(1 AS SIGNED) AS pg_core_mysql_identity_24";
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(socket, 0, &request);
            assert_eq!(mysql_read(socket), vec![1]);
            let cast_column = mysql_read(socket);
            assert_eq!(column_type(&cast_column), 253);
            assert_eq!(mysql_read(socket)[0], 0xfe);
            assert_eq!(mysql_read(socket), b"\x011");
            assert_eq!(mysql_read(socket)[0], 0xfe);
            // Freeze the existing bare scalar CAST metadata separately; the
            // lifecycle contract uses the typed table projection below.
            let table_sql = format!(
                "SELECT id AS pg_core_mysql_identity_24 FROM {database}.dialect_isolation WHERE id=CAST(31 AS SIGNED)"
            );
            let mut table_request = vec![3];
            table_request.extend_from_slice(table_sql.as_bytes());
            mysql_packet(socket, 0, &table_request);
            assert_eq!(mysql_read(socket), vec![1]);
            let table_column = mysql_read(socket);
            assert_eq!(column_type(&table_column), 3);
            assert_eq!(mysql_read(socket)[0], 0xfe);
            assert_eq!(mysql_read(socket), b"\x0231");
            assert_eq!(mysql_read(socket)[0], 0xfe);
            let mut request = vec![3];
            request.extend_from_slice(b"SELECT 1::int4");
            mysql_packet(socket, 0, &request);
            let error = mysql_read(socket);
            assert_eq!(error[0], 0xff);
            assert_eq!(u16::from_le_bytes(error[1..3].try_into().unwrap()), 1064);
            assert_eq!(&error[4..9], b"42000");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-lifecycle.jsonl"))
                .unwrap();
            writeln!(file, "{}", serde_json::json!({"phase":phase,"sql":"SELECT 1::int4", "code":1064,"state":"42000", "packet":error,"bare_cast_type_baseline":253,"bare_cast_column":cast_column,"table_cast_type":3,"table_cast_sql":table_sql,"table_cast_column":table_column})).unwrap();
        }
        let sql = format!("SELECT id AS v FROM {database}.dialect_isolation WHERE id=31");
        let mut request = vec![3];
        request.extend_from_slice(sql.as_bytes());
        mysql_packet(socket, 0, &request);
        assert_eq!(mysql_read(socket), vec![1]);
        let column = mysql_read(socket);
        assert_eq!(column_type(&column), 3);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let row = mysql_read(socket);
        assert_eq!(&row, b"\x0231");
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let mut request = vec![0x16];
        request.extend_from_slice(
            format!(
                "SELECT id AS v FROM {database}.dialect_isolation WHERE id={}",
                if task == 24 {
                    "CAST(? AS SIGNED)"
                } else if task == 12 {
                    "(?)"
                } else {
                    "?"
                }
            )
            .as_bytes(),
        );
        mysql_packet(socket, 0, &request);
        let prepared = mysql_read(socket);
        assert_eq!(prepared[0], 0);
        let id = &prepared[1..5];
        assert_eq!(u16::from_le_bytes(prepared[5..7].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(prepared[7..9].try_into().unwrap()), 1);
        let parameter = mysql_read(socket);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let prepared_column = mysql_read(socket);
        assert_eq!(column_type(&prepared_column), 3);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let mut request = vec![0x17];
        request.extend_from_slice(id);
        request.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
        request.extend_from_slice(&31_i32.to_le_bytes());
        mysql_packet(socket, 0, &request);
        assert_eq!(mysql_read(socket), vec![1]);
        let executed_column = mysql_read(socket);
        assert_eq!(column_type(&executed_column), 3);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let binary = mysql_read(socket);
        assert_eq!(&binary[..2], &[0, 0]);
        assert_eq!(i32::from_le_bytes(binary[2..6].try_into().unwrap()), 31);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        let mut close = vec![0x19];
        close.extend_from_slice(id);
        mysql_packet(socket, 0, &close);
        let record = serde_json::json!({"run": evidence.file_name().unwrap().to_str().unwrap(),
            "case_id": phase, "side": "mysql", "attempt": 1,
            "input": {"command": sql}, "observation": {"column": column, "text_row": row,
                "parameter": parameter, "prepared_column": prepared_column,
                "binary_row": binary, "executed_column": executed_column}, "outcome": "bypass_health"});
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.join("mysql-local.jsonl"))
            .unwrap();
        writeln!(file, "{record}").unwrap();
        file.sync_all().unwrap();
    };
    mysql_query(&mut mysql, "SET SESSION sql_mode = ''");
    mysql_query(&mut mysql, "SET NAMES utf8mb4 COLLATE utf8mb4_general_ci");
    let environment = mysql_query(
        &mut mysql,
        "SELECT @@sql_mode, @@character_set_connection, @@collation_connection",
    );
    assert_eq!(
        environment,
        vec![vec![
            Some(b"".to_vec()),
            Some(b"utf8mb4".to_vec()),
            Some(b"utf8mb4_general_ci".to_vec())
        ]]
    );
    std::fs::write(
        evidence.join("mysql-local-environment.json"),
        serde_json::to_string(&environment).unwrap(),
    )
    .unwrap();
    let baseline = mysql_query(&mut mysql, "SELECT 'Ab' ILIKE 'a%'");
    std::fs::write(
        evidence.join("mysql-legacy-extension.json"),
        serde_json::to_string(&baseline).unwrap(),
    )
    .unwrap();
    mysql_query(
        &mut mysql,
        &format!("CREATE TABLE {database}.dialect_isolation (id INT)"),
    );
    mysql_query(
        &mut mysql,
        &format!("INSERT INTO {database}.dialect_isolation VALUES (31)"),
    );
    if task == 4 {
        // Observe the existing MySQL extension inside a rolled-back transaction.
        // Keep its acceptance distinct from the official MySQL reference rejection.
        mysql_query(&mut mysql, "BEGIN");
        let baseline_sql =
            format!("INSERT INTO {database}.dialect_isolation VALUES (47) RETURNING id");
        let returned = mysql_query(&mut mysql, &baseline_sql);
        let stored = mysql_query(
            &mut mysql,
            &format!("SELECT id FROM {database}.dialect_isolation ORDER BY id"),
        );
        assert_eq!(
            stored,
            vec![vec![Some(b"31".to_vec())], vec![Some(b"47".to_vec())]]
        );
        mysql_query(&mut mysql, "ROLLBACK");
        std::fs::write(
            evidence.join("mysql-returning-baseline.json"),
            serde_json::json!({"sql": baseline_sql, "accepted": true,
                "returned": returned, "stored_before_rollback": stored,
                "rollback": true})
            .to_string(),
        )
        .unwrap();
    }
    if task == 9 {
        for sql in [
            "SELECT ARRAY[1,2]",
            "SELECT ARRAY[]",
            "SELECT ARRAY[NULL,1]",
            "SELECT ARRAY[$2,$1,$2]",
            "SELECT ARRAY[1,2",
        ] {
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(&mut mysql, 0, &request);
            let response = mysql_read(&mut mysql);
            assert_eq!(response[0], 0xff);
            assert_eq!(u16::from_le_bytes(response[1..3].try_into().unwrap()), 1064);
            assert_eq!(&response[4..9], b"42000");
            let record = serde_json::json!({"sql": sql, "error_code":1064, "sqlstate":"42000", "packet":response});
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.join("mysql-array-isolation.jsonl"))
                .unwrap();
            writeln!(file, "{record}").unwrap();
        }
        assert_eq!(
            mysql_query(&mut mysql, "SELECT 'ARRAY[1,2]' /* ARRAY[] */"),
            vec![vec![Some(b"ARRAY[1,2]".to_vec())]]
        );
    }
    if task == 11 {
        let mut baseline = vec![];
        for sql in [
            "SELECT ROW(1,2)",
            "SELECT ROW(1)",
            "SELECT ROW(1,ROW(2,3))",
            "SELECT ROW(1,",
        ] {
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            mysql_packet(&mut mysql, 0, &request);
            let response = mysql_read(&mut mysql);
            assert_eq!(
                response[0], 0xff,
                "freeze existing MySQL projection/syntax errors"
            );
            let expected = if sql == "SELECT ROW(1)" || sql == "SELECT ROW(1," {
                (1064, b"42000".as_slice())
            } else {
                (1105, b"HY000".as_slice())
            };
            assert_eq!(
                u16::from_le_bytes(response[1..3].try_into().unwrap()),
                expected.0
            );
            assert_eq!(&response[4..9], expected.1);
            baseline.push(serde_json::json!({"sql":sql, "error_code":u16::from_le_bytes(response[1..3].try_into().unwrap()), "sqlstate":String::from_utf8_lossy(&response[4..9]), "packet":response}));
        }
        std::fs::write(
            evidence.join("mysql-row-baseline.json"),
            serde_json::to_string(&baseline).unwrap(),
        )
        .unwrap();
        assert_eq!(
            mysql_query(&mut mysql, "SELECT ROW(1,2)=ROW(1,2)"),
            vec![vec![Some(b"1".to_vec())]]
        );
        assert_eq!(
            mysql_query(&mut mysql, "SELECT 'ROW(1,2)' /* ROW() */"),
            vec![vec![Some(b"ROW(1,2)".to_vec())]]
        );
    }
    checkpoint(&mut mysql, "before");
    let mut checkpoints = 0;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line.starts_with("PG_DIALECT_CHECKPOINT ") {
            checkpoint(&mut mysql, &line);
            checkpoints += 1;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success": status.success(), "code": status.code()}).to_string(),
    )
    .unwrap();
    drop(child);
    checkpoint(&mut mysql, "after");
    mysql_packet(&mut mysql, 0, &[1]);
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    assert_eq!(cleanup["database_dropped"], true);
    assert_eq!(cleanup["postgres_port_closed"], true);
    assert_eq!(cleanup["mysql_port_closed"], true);
    assert!(status.success(), "dialect handoff failed; see evidence");
    if task == 6 {
        assert_eq!(checkpoints, 10, "one libpq checkpoint per DELETE case");
        let baseline: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(evidence.join("mysql-local-delete-baseline.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(baseline["phase"], "before PG Parse");
        assert_eq!(baseline["accepted"], true);
        assert_eq!(baseline["executed"], false);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cases"], 10);
        assert_eq!(summary["unique_effective"], 6);
        assert!(summary["assertions"].as_u64().unwrap_or_default() > 0);
        assert_eq!(summary["using_gate_cases"], 2);
        assert_eq!(summary["semantic_returning_success"], 0);
        assert_eq!(summary["cleanup_ok"], true);
        return;
    }
    if task == 26 {
        assert_eq!(checkpoints, 17);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["unique_effective"], 17);
        assert_eq!(summary["prepare_describe_cases"], 15);
        assert_eq!(summary["execution_cases"], 10);
        assert_eq!(summary["full_dml_execution_cases"], 0);
        assert_eq!(summary["cleanup_ok"], true);
        return;
    }
    if task == 25 {
        assert_eq!(checkpoints, 8);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["unique_effective"], 8);
        assert_eq!(summary["cleanup_ok"], true);
        return;
    }
    if task == 24 {
        assert_eq!(checkpoints, 6);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 6);
        let observed = crate::runtime::DIALECT_EXECUTIONS.lock().unwrap();
        for (marker, dialect) in [
            (
                "pg_core_pg_identity_24",
                astersql_parser_ast::SqlDialect::PostgreSQL,
            ),
            (
                "pg_core_mysql_identity_24",
                astersql_parser_ast::SqlDialect::MySQL,
            ),
        ] {
            let entries = observed
                .iter()
                .filter(|(sql, _)| sql.contains(marker))
                .collect::<Vec<_>>();
            assert!(
                entries.len() >= 8,
                "missing current connection identity evidence: {marker}"
            );
            assert!(entries.iter().all(|(_, actual)| *actual == dialect));
        }
        return;
    }
    if task == 23 {
        assert_eq!(checkpoints, 13);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["unique_effective"], 13);
        assert_eq!(summary["diagnostic_cases"], 12);
        assert_eq!(summary["primary_prepare_cases"], 1);
        assert_eq!(summary["primary_describe_cases"], 1);
        assert_eq!(summary["primary_execute_cases"], 1);
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    if task == 22 {
        assert_eq!(checkpoints, 12);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        for (key, count) in [
            ("unique_effective", 12),
            ("primary_prepare_cases", 11),
            ("primary_describe_cases", 11),
            ("primary_execute_cases", 11),
            ("diagnostic_cases", 1),
        ] {
            assert_eq!(summary[key], count);
        }
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    if task == 21 {
        assert_eq!(checkpoints, 8);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        for (key, count) in [
            ("unique_effective", 5),
            ("unique_boundary_cases", 8),
            ("primary_prepare_cases", 1),
            ("primary_describe_cases", 1),
            ("primary_execute_cases", 1),
            ("diagnostic_cases", 4),
            ("capability_gate_cases", 3),
            ("full_recursive_execution_cases", 0),
        ] {
            assert_eq!(summary[key], count);
        }
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    if task == 20 {
        assert_eq!(checkpoints, 5);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        for (key, count) in [
            ("unique_effective", 5),
            ("primary_prepare_cases", 2),
            ("primary_describe_cases", 2),
            ("primary_execute_cases", 2),
            ("diagnostic_cases", 3),
        ] {
            assert_eq!(summary[key], count);
        }
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    if task == 19 {
        assert_eq!(checkpoints, 6);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 6);
        assert_eq!(summary["physical_dependency_cases"], 3);
        assert_eq!(summary["primary_prepare_cases"], 5);
        assert_eq!(summary["primary_describe_cases"], 5);
        assert_eq!(summary["primary_execute_cases"], 5);
        assert_eq!(summary["diagnostic_cases"], 1);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    if task == 18 {
        assert_eq!(checkpoints, 24);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 6);
        assert_eq!(summary["integer_dependency_cases"], 18);
        assert_eq!(summary["primary_prepare_cases"], 5);
        assert_eq!(summary["primary_describe_cases"], 5);
        assert_eq!(summary["primary_execute_cases"], 5);
        assert_eq!(summary["diagnostic_cases"], 1);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    if task == 17 {
        assert_eq!(checkpoints, 9);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 9);
        assert_eq!(summary["prepare_describe_cases"], 3);
        assert_eq!(summary["diagnostic_cases"], 6);
        assert_eq!(summary["full_dml_execution_cases"], 0);
        assert_eq!(
            pg_dialect_jsonl(&evidence.join("mysql-excluded.jsonl")).len(),
            9
        );
        return;
    }
    if task == 16 {
        assert_eq!(checkpoints, 5);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 5);
        return;
    }
    if task == 15 {
        assert_eq!(checkpoints, 8);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 8);
        assert!(summary["assertions"].as_u64().unwrap() > 0);
        assert_eq!(
            std::fs::read_to_string(evidence.join("mysql-identifier-isolation.jsonl"))
                .unwrap()
                .lines()
                .count(),
            10
        );
        return;
    }
    if task == 14 {
        assert_eq!(checkpoints, 11);
        assert_eq!(cleanup["other_database_dropped"], true);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 10);
        assert_eq!(summary["value_type_cases"], 6);
        assert_eq!(summary["gate_cases"], 1);
        return;
    }
    if task == 13 {
        assert_eq!(checkpoints, 9);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["syntax_eligible"], 9);
        assert_eq!(summary["gate_cases"], 0);
        assert_eq!(summary["value_type_cases"], 6);
        assert_eq!(summary["unique_effective"], 9);
        assert_eq!(summary["origin_metadata_mismatch_cases"], 0);
        assert_eq!(
            summary["unique_effective"].as_u64().unwrap()
                + summary["origin_metadata_mismatch_cases"].as_u64().unwrap(),
            9
        );
        assert_eq!(
            std::fs::read_to_string(evidence.join("mysql-local.jsonl"))
                .unwrap()
                .lines()
                .count(),
            11
        );
        assert_eq!(
            std::fs::read_to_string(evidence.join("mysql-identifier-isolation.jsonl"))
                .unwrap()
                .lines()
                .count(),
            11
        );
        return;
    }
    if task == 12 {
        assert_eq!(checkpoints, 10);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["unique_effective"], 10);
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["gate_cases"], 0);
        assert_eq!(summary["semantic_row_success"], 5);
        assert_eq!(summary["semantic_expression_success"], 7);
        return;
    }
    if task == 11 {
        assert_eq!(checkpoints, 10);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["unique_effective"], 10);
        assert_eq!(summary["semantic_row_success"], 7);
        assert_eq!(summary["gate_cases"], 0);
        assert_eq!(
            std::fs::read_to_string(evidence.join("mysql-local.jsonl"))
                .unwrap()
                .lines()
                .count(),
            12
        );
        return;
    }
    if task == 9 {
        assert_eq!(checkpoints, 6);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["syntax_eligible"], 6);
        assert_eq!(summary["gate_cases"], 0);
        assert_eq!(summary["semantic_array_success"], 3);
        assert_eq!(summary["unique_effective"], 6);
        assert_eq!(
            std::fs::read_to_string(evidence.join("mysql-local.jsonl"))
                .unwrap()
                .lines()
                .count(),
            8
        );
        return;
    }
    if task == 10 {
        assert_eq!(checkpoints, 8);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cases"], 8);
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["syntax_eligible"], 8);
        assert_eq!(summary["gate_cases"], 0);
        assert_eq!(summary["semantic_array_success"], 5);
        assert_eq!(summary["semantic_error_cases"], 3);
        assert_eq!(summary["unique_effective"], 8);
        assert!(summary["assertions"].as_u64().unwrap() >= 100);
        assert_eq!(summary["self_checks"], 2);
        let mysql_local = pg_dialect_jsonl(&evidence.join("mysql-local.jsonl"));
        let mysql_array_cases = mysql_local
            .iter()
            .filter(|record| record["mysql_error_code"].as_u64() == Some(1064))
            .filter_map(|record| record["case_id"].as_str())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(mysql_array_cases.len(), 8);
        let mysql: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(evidence.join("provenance.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mysql["reference"]["server_version_num"], "180006");
        assert!(mysql["mysql_reference_build"].is_object());
        let mysql_prepare: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(evidence.join("mysql-local-prepare.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mysql_prepare["prepared"], true);
        assert_eq!(mysql_prepare["mysql_type"], 253);
        assert_eq!(mysql_prepare["isolation_column_type"], 3);
        return;
    }
    if task == 5 {
        assert_eq!(checkpoints, 6);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cases"], 6);
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["syntax_eligible"], 6);
        assert_eq!(summary["unique_effective"], 5);
        assert_eq!(summary["update_from_gate_cases"], 1);
        assert_eq!(summary["update_execute_gate_cases"], 1);
        assert_eq!(summary["mysql_reference_cases"], 2);
        assert!(summary["assertions"].as_u64().unwrap() >= 100);
        assert_eq!(
            std::fs::read_to_string(evidence.join("mysql-update-from.jsonl"))
                .unwrap()
                .lines()
                .count(),
            6
        );
        let cases: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("cases.json")).unwrap())
                .unwrap();
        assert_eq!(cases.as_array().unwrap().len(), 6);
        let mysql: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(evidence.join("mysql-reference.json")).unwrap(),
        )
        .unwrap();
        assert!(
            mysql["identity"][0]
                .as_str()
                .unwrap()
                .starts_with("8.4.7\t")
        );
        assert_ne!(mysql["update_from"]["code"], 0);
        return;
    }
    if task == 7 {
        assert_eq!(checkpoints, 8);
        let summary = pg_dialect_07_audit(&evidence);
        assert_eq!(summary["cases"], 8);
        assert_eq!(summary["unique_effective"], 8);
        assert_eq!(summary["valid_prepare_describe_cases"], 3);
        assert_eq!(summary["syntax_negative_parse_cases"], 5);
        assert_eq!(summary["full_dml_semantic_successes"], 0);
        return;
    }
    if task == 8 {
        let cases: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("cases.json")).unwrap())
                .unwrap();
        let case_count = cases.as_array().unwrap().len();
        assert_eq!(checkpoints, case_count);
        let mysql_local_cases = std::fs::read_to_string(evidence.join("mysql-local.jsonl"))
            .unwrap()
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .is_ok_and(|record| record["postgresql_sql"].is_string())
            })
            .count();
        assert_eq!(mysql_local_cases, case_count);
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["cases"], case_count);
        assert_eq!(summary["unique_effective"], case_count);
        assert_eq!(summary["valid_prepare_describe_cases"], 3);
        assert_eq!(summary["syntax_negative_parse_cases"], case_count - 3);
        assert_eq!(summary["full_dml_semantic_successes"], 0);
        assert_eq!(summary["cleanup_ok"], true);
        assert_eq!(summary["failures"], serde_json::json!([]));
        return;
    }
    assert_eq!(checkpoints, if task == 4 { 8 } else { 10 });
    let summary_path = evidence.join("summary.json");
    let mut summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
    assert_eq!(summary["cleanup_ok"], true);
    assert_eq!(summary["syntax_eligible"], if task == 4 { 8 } else { 10 });
    assert_eq!(
        summary["self_checks"],
        if task == 1 {
            15
        } else if task == 2 {
            14
        } else if task == 3 {
            13
        } else {
            21
        }
    );
    assert_eq!(
        std::fs::read_to_string(evidence.join("mysql-local.jsonl"))
            .unwrap()
            .lines()
            .count(),
        if task == 4 { 10 } else { 12 }
    );
    if task == 4 {
        // Metadata remains read-only; INSERT execution now has rollback evidence.
        assert_eq!(summary["gate_cases"], 0);
        assert_eq!(summary["unique_effective"], 8);
        assert_eq!(summary["returning_metadata_success"], 4);
        assert_eq!(summary["semantic_returning_success"], 4);
    } else {
        summary["unique_effective"] = 10.into();
    }
    std::fs::write(summary_path, summary.to_string()).unwrap();
}

#[test]
fn pg_temporal_date_diff() {
    use std::io::BufRead;
    use std::process::Stdio;
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-date-evidence")
        .join(&run);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG_DATE_EVIDENCE_DIR={}", evidence.display());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_date_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup_guard = Cleanup(|| {
        server.close();
        let record = serde_json::json!({"database_dropped": native.execute(&format!("DROP DATABASE {database}")).is_ok(),
            "postgres_port_closed": TcpStream::connect(address).is_err(), "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(&mut mysql, "SET SESSION sql_mode = ''");
    mysql_query(
        &mut mysql,
        "CREATE TABLE date_isolation (id INT PRIMARY KEY, d DATE, ts DATETIME(6))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO date_isolation VALUES (1, '0000-00-00', '2024-02-29 12:34:56.123456'), (2, '2024-02-29', NULL)",
    );
    // Retain raw MySQL column definitions, including type and decimals (Fsp),
    // and row payloads. Repeated writes prove the same connection stays usable.
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        mysql_query(mysql, "UPDATE date_isolation SET id=3 WHERE id=2");
        mysql_query(mysql, "UPDATE date_isolation SET id=2 WHERE id=3");
        assert_eq!(
            mysql_query(mysql, "SELECT @@sql_mode"),
            vec![vec![Some(b"".to_vec())]]
        );
        let sql = "SELECT d, ts FROM date_isolation ORDER BY id";
        let mut request = vec![3];
        request.extend_from_slice(sql.as_bytes());
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        let mut types = Vec::new();
        for column in &columns {
            let mut at = 0;
            for _ in 0..6 {
                let n = usize::from(column[at]);
                assert!(n < 251);
                at += n + 1;
            }
            assert_eq!(column[at], 12);
            types.push((column[at + 7], column[at + 10]));
        }
        assert_eq!(types, vec![(10, 0), (12, 6)]);
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let mut rows = Vec::new();
        loop {
            let row = mysql_read(mysql);
            if row[0] == 0xfe && row.len() < 9 {
                break;
            }
            assert_ne!(row[0], 0xff);
            rows.push(row);
        }
        assert_eq!(
            rows,
            vec![
                [
                    b"\x0a0000-00-00".as_slice(),
                    b"\x1a2024-02-29 12:34:56.123456"
                ]
                .concat(),
                [b"\x0a2024-02-29".as_slice(), b"\xfb"].concat()
            ]
        );
        let record = serde_json::json!({"phase":phase, "sql_mode":"", "columns":columns, "rows":rows, "types_fsp":types});
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            record.to_string(),
        )
        .unwrap();
        (columns, rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "date-differential".into(),
            ])
            .env("PG_DATE_EVIDENCE_DIR", &evidence)
            .env("PG_DATE_RUST_BINARY", std::env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_DATE_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success":status.success(),"code":status.code()}).to_string(),
    )
    .unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup[key], true);
    }
    assert!(status.success(), "date differential client failed");
    assert!(middle, "missing MySQL middle checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["capabilities"].as_array().unwrap().len(), 7);
    assert_eq!(summary["cases"], 303);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
}

#[test]
fn pg_temporal_time_diff() {
    use std::io::BufRead;
    use std::process::Stdio;
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-time-evidence")
        .join(&run);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG_TIME_EVIDENCE_DIR={}", evidence.display());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_time_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup_guard = Cleanup(|| {
        server.close();
        let record = serde_json::json!({"database_dropped": native.execute(&format!("DROP DATABASE {database}")).is_ok(),
            "postgres_port_closed": TcpStream::connect(address).is_err(), "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(&mut mysql, "SET SESSION sql_mode = ''");
    mysql_query(
        &mut mysql,
        "CREATE TABLE time_isolation (id INT PRIMARY KEY, t TIME(6))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO time_isolation VALUES (1, '-00:00:01'), (2, '25:00:00'), (3, '838:59:59')",
    );
    // Retain raw MySQL column definitions, including type and decimals (Fsp),
    // and row payloads. Repeated writes prove the same connection stays usable.
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        mysql_query(mysql, "UPDATE time_isolation SET id=4 WHERE id=2");
        mysql_query(mysql, "UPDATE time_isolation SET id=2 WHERE id=4");
        assert_eq!(
            mysql_query(mysql, "SELECT @@sql_mode"),
            vec![vec![Some(b"".to_vec())]]
        );
        let sql = "SELECT t FROM time_isolation ORDER BY id";
        let mut request = vec![3];
        request.extend_from_slice(sql.as_bytes());
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![1]);
        let columns = [mysql_read(mysql)];
        let mut types = Vec::new();
        for column in &columns {
            let mut at = 0;
            for _ in 0..6 {
                let n = usize::from(column[at]);
                assert!(n < 251);
                at += n + 1;
            }
            assert_eq!(column[at], 12);
            types.push((column[at + 7], column[at + 10]));
        }
        assert_eq!(types, vec![(11, 6)]);
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let mut rows = Vec::new();
        loop {
            let row = mysql_read(mysql);
            if row[0] == 0xfe && row.len() < 9 {
                break;
            }
            assert_ne!(row[0], 0xff);
            rows.push(row);
        }
        assert_eq!(
            rows,
            vec![
                b"\x10-00:00:01.000000".to_vec(),
                b"\x0f25:00:00.000000".to_vec(),
                b"\x10838:59:59.000000".to_vec()
            ]
        );
        let record = serde_json::json!({"phase":phase, "sql_mode":"", "columns":columns, "rows":rows, "types_fsp":types});
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            record.to_string(),
        )
        .unwrap();
        (columns, rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "time-differential".into(),
            ])
            .env("PG_TIME_EVIDENCE_DIR", &evidence)
            .env("PG_TIME_RUST_BINARY", std::env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_TIME_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success":status.success(),"code":status.code()}).to_string(),
    )
    .unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup[key], true);
    }
    assert!(status.success(), "time differential client failed");
    assert!(middle, "missing MySQL middle checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["capabilities"].as_array().unwrap().len(), 6);
    assert_eq!(summary["cases"], 292);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
}

#[test]
fn pg_temporal_ts_diff() {
    use std::io::BufRead;
    use std::process::Stdio;
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-ts-evidence")
        .join(&run);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG_TS_EVIDENCE_DIR={}", evidence.display());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_ts_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup_guard = Cleanup(|| {
        server.close();
        let record = serde_json::json!({"database_dropped": native.execute(&format!("DROP DATABASE {database}")).is_ok(),
            "postgres_port_closed": TcpStream::connect(address).is_err(), "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(&mut mysql, "SET SESSION sql_mode = ''");
    mysql_query(&mut mysql, "SET time_zone = 'UTC'");
    mysql_query(
        &mut mysql,
        "CREATE TABLE ts_isolation (id INT PRIMARY KEY, d DATETIME(6), t TIMESTAMP(6))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO ts_isolation VALUES (1, '2024-03-10 02:30:00', '2024-03-10 02:30:00'), (2, '0000-00-00 00:00:00', '0000-00-00 00:00:00')",
    );
    // Retain raw MySQL column definitions, including type and decimals (Fsp),
    // and row payloads. Repeated writes prove the same connection stays usable.
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        mysql_query(mysql, "UPDATE ts_isolation SET id=4 WHERE id=2");
        mysql_query(mysql, "UPDATE ts_isolation SET id=2 WHERE id=4");
        assert_eq!(
            mysql_query(mysql, "SELECT @@sql_mode"),
            vec![vec![Some(b"".to_vec())]]
        );
        for zone in ["UTC", "Asia/Shanghai", "America/New_York"] {
            mysql_query(mysql, &format!("SET time_zone = '{zone}'"));
            let values = mysql_query(mysql, "SELECT d, t FROM ts_isolation WHERE id=1");
            assert_eq!(
                values,
                vec![vec![Some(b"2024-03-10 02:30:00.000000".to_vec()); 2]]
            );
        }
        mysql_query(mysql, "SET time_zone = 'UTC'");
        let sql = "SELECT d, t FROM ts_isolation ORDER BY id";
        let mut request = vec![3];
        request.extend_from_slice(sql.as_bytes());
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        let mut types = Vec::new();
        for column in &columns {
            let mut at = 0;
            for _ in 0..6 {
                let n = usize::from(column[at]);
                assert!(n < 251);
                at += n + 1;
            }
            assert_eq!(column[at], 12);
            types.push((column[at + 7], column[at + 10]));
        }
        assert_eq!(types, vec![(12, 6), (7, 6)]);
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let mut rows = Vec::new();
        loop {
            let row = mysql_read(mysql);
            if row[0] == 0xfe && row.len() < 9 {
                break;
            }
            assert_ne!(row[0], 0xff);
            rows.push(row);
        }
        assert_eq!(
            rows,
            vec![
                [
                    b"\x1a2024-03-10 02:30:00.000000".as_slice(),
                    b"\x1a2024-03-10 02:30:00.000000"
                ]
                .concat(),
                [
                    b"\x1a0000-00-00 00:00:00.000000".as_slice(),
                    b"\x1a0000-00-00 00:00:00.000000"
                ]
                .concat(),
            ]
        );
        let record = serde_json::json!({"phase":phase, "sql_mode":"", "columns":columns, "rows":rows, "types_fsp":types});
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            record.to_string(),
        )
        .unwrap();
        (columns, rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "timestamp-differential".into(),
            ])
            .env("PG_TS_EVIDENCE_DIR", &evidence)
            .env("PG_TS_RUST_BINARY", std::env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_TS_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success":status.success(),"code":status.code()}).to_string(),
    )
    .unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup[key], true);
    }
    assert!(status.success(), "timestamp differential client failed");
    assert!(middle, "missing MySQL middle checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["capabilities"].as_array().unwrap().len(), 7);
    assert_eq!(summary["cases"], 423);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
}

#[test]
fn pg_temporal_tz_diff() {
    use std::io::BufRead;
    use std::process::Stdio;
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-tz-evidence")
        .join(&run);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG_TZ_EVIDENCE_DIR={}", evidence.display());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_tz_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup_guard = Cleanup(|| {
        server.close();
        let record = serde_json::json!({"database_dropped": native.execute(&format!("DROP DATABASE {database}")).is_ok(),
            "postgres_port_closed": TcpStream::connect(address).is_err(), "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(&mut mysql, "SET SESSION sql_mode = ''");
    mysql_query(&mut mysql, "SET time_zone = 'UTC'");
    mysql_query(
        &mut mysql,
        "CREATE TABLE ts_isolation (id INT PRIMARY KEY, d DATETIME(6), t TIMESTAMP(6))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO ts_isolation VALUES (1, '2024-03-10 02:30:00', '2024-03-10 02:30:00'), (2, '0000-00-00 00:00:00', '0000-00-00 00:00:00')",
    );
    // Retain raw MySQL column definitions, including type and decimals (Fsp),
    // and row payloads. Repeated writes prove the same connection stays usable.
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        mysql_query(mysql, "UPDATE ts_isolation SET id=4 WHERE id=2");
        mysql_query(mysql, "UPDATE ts_isolation SET id=2 WHERE id=4");
        assert_eq!(
            mysql_query(mysql, "SELECT @@sql_mode"),
            vec![vec![Some(b"".to_vec())]]
        );
        for zone in ["UTC", "Asia/Shanghai", "America/New_York"] {
            mysql_query(mysql, &format!("SET time_zone = '{zone}'"));
            let values = mysql_query(mysql, "SELECT d, t FROM ts_isolation WHERE id=1");
            assert_eq!(
                values,
                vec![vec![Some(b"2024-03-10 02:30:00.000000".to_vec()); 2]]
            );
        }
        mysql_query(mysql, "SET time_zone = 'UTC'");
        let sql = "SELECT d, t FROM ts_isolation ORDER BY id";
        let mut request = vec![3];
        request.extend_from_slice(sql.as_bytes());
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        let mut types = Vec::new();
        for column in &columns {
            let mut at = 0;
            for _ in 0..6 {
                let n = usize::from(column[at]);
                assert!(n < 251);
                at += n + 1;
            }
            assert_eq!(column[at], 12);
            types.push((column[at + 7], column[at + 10]));
        }
        assert_eq!(types, vec![(12, 6), (7, 6)]);
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let mut rows = Vec::new();
        loop {
            let row = mysql_read(mysql);
            if row[0] == 0xfe && row.len() < 9 {
                break;
            }
            assert_ne!(row[0], 0xff);
            rows.push(row);
        }
        assert_eq!(
            rows,
            vec![
                [
                    b"\x1a2024-03-10 02:30:00.000000".as_slice(),
                    b"\x1a2024-03-10 02:30:00.000000"
                ]
                .concat(),
                [
                    b"\x1a0000-00-00 00:00:00.000000".as_slice(),
                    b"\x1a0000-00-00 00:00:00.000000"
                ]
                .concat(),
            ]
        );
        let record = serde_json::json!({"phase":phase, "sql_mode":"", "columns":columns, "rows":rows, "types_fsp":types});
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            record.to_string(),
        )
        .unwrap();
        (columns, rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "timestamptz-differential".into(),
            ])
            .env("PG_TZ_EVIDENCE_DIR", &evidence)
            .env("PG_TZ_RUST_BINARY", std::env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_TZ_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success":status.success(),"code":status.code()}).to_string(),
    )
    .unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup[key], true);
    }
    assert!(status.success(), "timestamptz differential client failed");
    assert!(middle, "missing MySQL middle checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["capabilities"].as_array().unwrap().len(), 7);
    assert_eq!(summary["cases"], 517);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
}

#[test]
fn pg_temporal_iv_diff() {
    use std::io::BufRead;
    use std::process::Stdio;
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-iv-evidence")
        .join(&run);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG_IV_EVIDENCE_DIR={}", evidence.display());
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg_iv_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup_guard = Cleanup(|| {
        server.close();
        let record = serde_json::json!({"database_dropped": native.execute(&format!("DROP DATABASE {database}")).is_ok(),
            "postgres_port_closed": TcpStream::connect(address).is_err(), "mysql_port_closed": TcpStream::connect(mysql_address).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(&mut mysql, "SET SESSION sql_mode = ''");
    mysql_query(&mut mysql, "SET time_zone = 'UTC'");
    mysql_query(
        &mut mysql,
        "CREATE TABLE ts_isolation (id INT PRIMARY KEY, d DATETIME(6), t TIMESTAMP(6))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO ts_isolation VALUES (1, '2024-03-10 02:30:00', '2024-03-10 02:30:00'), (2, '0000-00-00 00:00:00', '0000-00-00 00:00:00')",
    );
    mysql_query(
        &mut mysql,
        "CREATE TABLE iv_isolation (id INT PRIMARY KEY, t TIME(6))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO iv_isolation VALUES (1, '-51:00:00.000001'), (2, '838:59:59'), (3, NULL)",
    );
    // Retain raw MySQL column definitions, including type and decimals (Fsp),
    // and row payloads. Repeated writes prove the same connection stays usable.
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        use astersql_types::pg_temporal::PgInterval;
        use astersql_types::time::{ParseDuration, StrictContext};
        let times = mysql_query(mysql, "SELECT t FROM iv_isolation ORDER BY id");
        assert_eq!(
            times,
            vec![
                vec![Some(b"-51:00:00.000001".to_vec())],
                vec![Some(b"838:59:59.000000".to_vec())],
                vec![None]
            ]
        );
        let mut time_request = vec![3];
        time_request.extend_from_slice(b"SELECT t FROM iv_isolation ORDER BY id");
        mysql_packet(mysql, 0, &time_request);
        assert_eq!(mysql_read(mysql), vec![1]);
        let time_column = mysql_read(mysql);
        let mut at = 0;
        for _ in 0..6 {
            at += 1 + usize::from(time_column[at]);
        }
        assert_eq!((time_column[at + 7], time_column[at + 10]), (11, 6));
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let time_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        for (row, micros) in
            times
                .iter()
                .zip([Some(-183_600_000_001), Some(3_020_399_000_000), None])
        {
            let bridged = row[0].as_ref().map(|raw| {
                let source = std::str::from_utf8(raw).unwrap();
                let native = ParseDuration(&StrictContext, source, 6).unwrap().0;
                let pg = PgInterval::from_mysql_duration(native).unwrap();
                assert_eq!(pg.components(), (0, 0, micros.unwrap()));
                assert_eq!(pg.to_mysql_duration(6).unwrap(), native);
                pg.to_binary().to_vec()
            });
            assert_eq!(bridged.is_some(), micros.is_some());
        }
        mysql_query(mysql, "UPDATE iv_isolation SET id=4 WHERE id=3");
        mysql_query(mysql, "UPDATE iv_isolation SET id=3 WHERE id=4");
        mysql_query(mysql, "UPDATE ts_isolation SET id=4 WHERE id=2");
        mysql_query(mysql, "UPDATE ts_isolation SET id=2 WHERE id=4");
        assert_eq!(
            mysql_query(mysql, "SELECT @@sql_mode"),
            vec![vec![Some(b"".to_vec())]]
        );
        for zone in ["UTC", "Asia/Shanghai", "America/New_York"] {
            mysql_query(mysql, &format!("SET time_zone = '{zone}'"));
            let values = mysql_query(mysql, "SELECT d, t FROM ts_isolation WHERE id=1");
            assert_eq!(
                values,
                vec![vec![Some(b"2024-03-10 02:30:00.000000".to_vec()); 2]]
            );
        }
        mysql_query(mysql, "SET time_zone = 'UTC'");
        let sql = "SELECT d, t FROM ts_isolation ORDER BY id";
        let mut request = vec![3];
        request.extend_from_slice(sql.as_bytes());
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        let mut types = Vec::new();
        for column in &columns {
            let mut at = 0;
            for _ in 0..6 {
                let n = usize::from(column[at]);
                assert!(n < 251);
                at += n + 1;
            }
            assert_eq!(column[at], 12);
            types.push((column[at + 7], column[at + 10]));
        }
        assert_eq!(types, vec![(12, 6), (7, 6)]);
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let mut rows = Vec::new();
        loop {
            let row = mysql_read(mysql);
            if row[0] == 0xfe && row.len() < 9 {
                break;
            }
            assert_ne!(row[0], 0xff);
            rows.push(row);
        }
        assert_eq!(
            rows,
            vec![
                [
                    b"\x1a2024-03-10 02:30:00.000000".as_slice(),
                    b"\x1a2024-03-10 02:30:00.000000"
                ]
                .concat(),
                [
                    b"\x1a0000-00-00 00:00:00.000000".as_slice(),
                    b"\x1a0000-00-00 00:00:00.000000"
                ]
                .concat(),
            ]
        );
        let record = serde_json::json!({"phase":phase, "sql_mode":"", "columns":columns, "rows":rows, "types_fsp":types, "interval_bridge_native_rows":times, "interval_bridge_column":time_column, "interval_bridge_raw_rows":time_rows});
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            record.to_string(),
        )
        .unwrap();
        (columns, rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg_core_libpq.py"
            ))
            .args([
                address.port().to_string(),
                database.clone(),
                "interval-differential".into(),
            ])
            .env("PG_IV_EVIDENCE_DIR", &evidence)
            .env("PG_IV_RUST_BINARY", std::env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_IV_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    std::fs::write(
        evidence.join("child-exit.json"),
        serde_json::json!({"success":status.success(),"code":status.code()}).to_string(),
    )
    .unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    if status.success() {
        use astersql_types::pg_temporal::PgInterval;
        let observed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(evidence.join("aster.json")).unwrap())
                .unwrap();
        for (index, expected) in [
            (0, None),
            (2, None),
            (11, Some("-51:00:00.000000")),
            (12, None),
            (13, Some("-51:00:00.000001")),
        ] {
            let hex = observed[format!("value-{index}-1-1")]["rows"][0][0]
                .as_str()
                .unwrap();
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect();
            let pg = PgInterval::from_binary(&bytes).unwrap();
            if let Some(expected) = expected {
                let native = pg.to_mysql_duration(6).unwrap();
                assert_eq!(
                    mysql_query(
                        &mut mysql,
                        &format!("SELECT CAST('{}' AS TIME(6))", native.String())
                    ),
                    vec![vec![Some(expected.as_bytes().to_vec())]]
                );
            } else {
                assert_eq!(pg.to_mysql_duration(6).unwrap_err().sqlstate(), "0A000");
                assert_eq!(
                    mysql_query(&mut mysql, "SELECT 1"),
                    vec![vec![Some(b"1".to_vec())]]
                );
            }
        }
    }
    mysql_packet(&mut mysql, 0, &[1]);
    drop(cleanup_guard);
    let cleanup: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup[key], true);
    }
    assert!(status.success(), "interval differential client failed");
    assert!(middle, "missing MySQL middle checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["negative_controls"], 3);
    assert_eq!(summary["capabilities"].as_array().unwrap().len(), 7);
    assert_eq!(summary["cases"], 608);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["aster"], true);
}

#[test]
fn pg05_uuid_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_uuid_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-uuid-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_UUID_EVIDENCE_DIR={}", evidence.display());
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE uuid_isolation (id INT PRIMARY KEY, v CHAR(36), b BINARY(16))",
    );
    mysql_query(
        &mut mysql,
        "INSERT INTO uuid_isolation VALUES (1, '00112233-4455-6677-8899-aabbccddeeff', 'abcdefghijklmnop'), (2, NULL, NULL)",
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM uuid_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![
                    Some(b"00112233-4455-6677-8899-aabbccddeeff".to_vec()),
                    Some(b"abcdefghijklmnop".to_vec())
                ],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM uuid_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for column in &columns {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], 254); // MySQL STRING, preserving CHAR/BINARY.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_uuid_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_UUID_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    std::fs::write(
        evidence.join("rust-cleanup.json"),
        r#"{"database_dropped":true,"postgres_port_closed":true,"mysql_port_closed":true}"#,
    )
    .unwrap();
    assert!(status.success(), "UUID differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    let supplemental = std::env::var("PG05_UUID_SUPPLEMENTAL").as_deref() == Ok("1");
    if !supplemental {
        assert_eq!(summary["reference_version_num"], 180006);
        assert_eq!(summary["passed"], true);
    }
    assert!(summary["cases"].as_u64().unwrap() >= 1200);
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_json_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_json_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-json-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_JSON_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_json_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_JSON_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "JSON differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 284);
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_jsonb_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_jsonb_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-jsonb-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_JSONB_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_jsonb_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_JSONB_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "JSONB differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 472);
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_shape_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-shape-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_shape_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 318);
    assert_eq!(summary["tcp_cases"], 336);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_text_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-text-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_text_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 364);
    assert_eq!(summary["tcp_cases"], 332);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_bool_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-bool-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_bool_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 870);
    assert_eq!(summary["scalar_cases"], 518);
    assert_eq!(summary["tcp_cases"], 340);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}
#[test]
fn pg05_array_int2_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-int2-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_int2_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 346);
    assert_eq!(summary["scalar_cases"], 18);
    assert_eq!(summary["tcp_cases"], 360);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_int8_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-int8-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_int8_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 378);
    assert_eq!(summary["scalar_cases"], 34);
    assert_eq!(summary["tcp_cases"], 392);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_bytea_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-bytea-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_bytea_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 348);
    assert_eq!(summary["scalar_cases"], 20);
    assert_eq!(summary["constructor_cases"], 20);
    assert_eq!(summary["tcp_cases"], 348);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_numeric_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-numeric-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_numeric_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 300);
    assert_eq!(summary["scalar_cases"], 28);
    assert_eq!(summary["constructor_cases"], 28);
    assert_eq!(summary["typmod_cases"], 64);
    assert_eq!(summary["typmod_rejections"], 20);
    assert_eq!(summary["noncanonical_cases"], 20);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 300);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_float4_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-float4-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_float4_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 360);
    assert_eq!(summary["scalar_cases"], 68);
    assert_eq!(summary["constructor_cases"], 68);
    assert_eq!(summary["tcp_cases"], 372);
    assert_eq!(summary["nan_bit_cases"], 12);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_float8_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-float8-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_float8_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 360);
    assert_eq!(summary["scalar_cases"], 68);
    assert_eq!(summary["constructor_cases"], 68);
    assert_eq!(summary["tcp_cases"], 372);
    assert_eq!(summary["nan_bit_cases"], 12);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_varchar_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-varchar-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_varchar_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 424);
    assert_eq!(summary["modifier_cases"], 60);
    assert_eq!(summary["sql_cases"], 9);
    assert_eq!(summary["tcp_cases"], 372);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_bpchar_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-bpchar-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_bpchar_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 460);
    assert_eq!(summary["modifier_cases"], 96);
    assert_eq!(summary["sql_cases"], 19);
    assert_eq!(summary["tcp_cases"], 396);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_date_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-date-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_date_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 500);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 300);
    assert_eq!(summary["sql_cases"], 8);
    assert_eq!(summary["constructor_cases"], 48);

    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_time_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-time-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_time_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 494);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 720);
    assert_eq!(summary["sql_cases"], 8);
    assert_eq!(summary["constructor_cases"], 28);
    assert_eq!(summary["precision_cases"], 168);

    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_timestamp_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-timestamp-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_timestamp_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 494);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 650);
    assert_eq!(summary["sql_cases"], 8);
    assert_eq!(summary["constructor_cases"], 48);
    assert_eq!(summary["precision_cases"], 308);

    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_timestamptz_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-timestamptz-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_timestamptz_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 494);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 650);
    assert_eq!(summary["sql_cases"], 8);
    assert_eq!(summary["constructor_cases"], 48);
    assert_eq!(summary["precision_cases"], 308);
    assert_eq!(summary["timezone_cases"], 222);

    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_interval_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-interval-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_interval_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 490);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 650);
    assert_eq!(summary["sql_cases"], 8);
    assert_eq!(summary["constructor_cases"], 48);
    assert_eq!(summary["precision_cases"], 2520);
    assert_eq!(summary["style_cases"], 560);
    assert_eq!(summary["scalar_cases"], 560);

    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_uuid_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-uuid-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_uuid_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 1300);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 400);
    assert_eq!(summary["sql_cases"], 7);
    assert_eq!(summary["constructor_cases"], 12);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_json_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-json-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_json_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 250);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 300);
    assert_eq!(summary["sql_cases"], 7);
    assert_eq!(summary["constructor_cases"], 12);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg05_array_jsonb_libpq_four_directions() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let database = format!("pg05_array_{}_{}", std::process::id(), pg.port());
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg05-array-jsonb-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG05_ARRAY_EVIDENCE_DIR={}", evidence.display());
    let cleanup = Cleanup(|| {
        server.close();
        let dropped = native.execute(&format!("DROP DATABASE {database}")).is_ok();
        let record = serde_json::json!({"database_dropped":dropped,
            "postgres_port_closed":TcpStream::connect(pg).is_err(),
            "mysql_port_closed":TcpStream::connect(mysql_addr).is_err()});
        let _ = std::fs::write(evidence.join("rust-cleanup.json"), record.to_string());
    });
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let mut mysql = TcpStream::connect(mysql_addr).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE TABLE json_isolation (id INT PRIMARY KEY, v JSON, b VARCHAR(64))",
    );
    mysql_query(
        &mut mysql,
        r#"INSERT INTO json_isolation VALUES (1, 'null', '{"b":1,"a":2}'), (2, '"null"', 'null'), (3, NULL, NULL)"#,
    );
    let checkpoint = |mysql: &mut TcpStream, phase: &str| {
        let rows = mysql_query(mysql, "SELECT v, b FROM json_isolation ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Some(b"null".to_vec()), Some(br#"{"b":1,"a":2}"#.to_vec())],
                vec![Some(br#""null""#.to_vec()), Some(b"null".to_vec())],
                vec![None, None]
            ]
        );
        let mut request = vec![3];
        request.extend_from_slice(b"SELECT v, b FROM json_isolation ORDER BY id");
        mysql_packet(mysql, 0, &request);
        assert_eq!(mysql_read(mysql), vec![2]);
        let columns = [mysql_read(mysql), mysql_read(mysql)];
        for (column, expected_type) in columns.iter().zip([245, 253]) {
            let mut at = 0;
            for _ in 0..6 {
                let len = usize::from(column[at]);
                assert!(len < 251);
                at += len + 1;
            }
            assert_eq!(column[at], 12);
            assert_eq!(column[at + 7], expected_type); // MySQL JSON and ordinary VARCHAR.
        }
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        let raw_rows = [mysql_read(mysql), mysql_read(mysql), mysql_read(mysql)];
        assert_eq!(mysql_read(mysql)[0], 0xfe);
        std::fs::write(
            evidence.join(format!("mysql-{phase}.json")),
            serde_json::json!({"rows":rows,"columns":columns,"raw_rows":raw_rows}).to_string(),
        )
        .unwrap();
        (rows, columns, raw_rows)
    };
    let baseline = checkpoint(&mut mysql, "before");
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            // EOF releases the Python checkpoint; its finally closes libpq and reference.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg05_array_jsonb_libpq.py"
            ))
            .arg(pg.port().to_string())
            .arg(&database)
            .arg(&evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG05_ARRAY_MID" {
            assert_eq!(checkpoint(&mut mysql, "during"), baseline);
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    assert_eq!(checkpoint(&mut mysql, "after"), baseline);
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
    let cleanup_record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("rust-cleanup.json")).unwrap())
            .unwrap();
    for key in [
        "database_dropped",
        "postgres_port_closed",
        "mysql_port_closed",
    ] {
        assert_eq!(cleanup_record[key], true);
    }
    assert!(status.success(), "array differential client failed");
    assert!(middle, "missing concurrent MySQL checkpoint");
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(evidence.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["reference_version_num"], 180006);
    assert_eq!(summary["mode"], "differential");
    assert_eq!(summary["passed"], true);
    assert!(summary["cases"].as_u64().unwrap() >= 250);
    assert!(summary["tcp_cases"].as_u64().unwrap() >= 300);
    assert_eq!(summary["sql_cases"], 7);
    assert_eq!(summary["constructor_cases"], 12);
    assert_eq!(summary["raw_clients_closed"], true);
    assert_eq!(summary["mismatches"], serde_json::json!([]));
    for key in [
        "reference_port_closed",
        "clients_closed",
        "reference_directory_removed",
    ] {
        assert_eq!(summary[key], true);
    }
}

#[test]
fn pg_function_23() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/pg_function_23_libpq.py"
    );
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("function23_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-function23-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG_FUNCTION23_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env(
            "PG_FUNCTION23_RUST_BINARY",
            std::env::current_exe().unwrap(),
        )
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg_function_23_mysql_prepare_metadata() {
    use crate::mysql_compat_test_support::{
        CLIENT_DEPRECATE_EOF, MysqlCompatServer, TextValue, WireResponse,
    };
    let server = MysqlCompatServer::start().unwrap();
    for capability in [0, CLIENT_DEPRECATE_EOF] {
        let mut client = server.connect_root(capability, None).unwrap();
        let prepared = client.prepare("SELECT ? AS v").unwrap();
        assert_eq!(prepared.parameter_count, 1);
        assert_eq!(prepared.columns.len(), 1);
        client.close_prepared(prepared.statement_id).unwrap();
        let WireResponse::ResultSet(result) = client.query("SELECT 1 AS v").unwrap() else {
            panic!("prepare metadata left the connection out of sync");
        };
        assert_eq!(result.rows, vec![vec![TextValue::Bytes(b"1".to_vec())]]);
    }
}

#[test]
fn pg_function_24() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/pg_function_24_libpq.py"
    );
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("function24_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-function24-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG_FUNCTION24_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env(
            "PG_FUNCTION24_RUST_BINARY",
            std::env::current_exe().unwrap(),
        )
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg_function_24_signed_local() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut client = server.connect_root(0, None).unwrap();
    // Selection must precede ABS evaluation: even the minimum has no overflow
    // when WHERE eliminates the candidate row.
    for source in ["-17", "NULL", "-9223372036854775808"] {
        let WireResponse::ResultSet(result) = client
            .query(&format!(
                "SELECT abs(CAST({source} AS SIGNED)) AS v WHERE false"
            ))
            .unwrap()
        else {
            panic!("empty signed ABS projection must succeed")
        };
        assert!(result.rows.is_empty(), "WHERE false must select no rows");
        assert_eq!(result.columns[0].column_type, 8);
        assert_eq!(result.columns[0].decimals, 0);
        assert_ne!(result.columns[0].flags & 128, 0, "numeric BinaryFlag");
    }
    let WireResponse::ResultSet(result) = client
        .query("SELECT abs(CAST(-9007199254740993 AS SIGNED)) AS v")
        .unwrap()
    else {
        panic!("signed ABS query must succeed")
    };
    assert_eq!(
        result.rows,
        vec![vec![TextValue::Bytes(b"9007199254740993".to_vec())]]
    );
    assert_eq!(result.columns[0].decimals, 0);
    for empty in [false, true] {
        let sql = format!(
            "SELECT abs(CAST(? AS SIGNED)) AS v{}",
            if empty { " WHERE false" } else { "" }
        );
        let prepared = client.prepare(&sql).unwrap();
        assert_eq!(prepared.columns[0].decimals, 0);
        assert_eq!(
            prepared.columns[0].column_length, 22,
            "Go signed CAST width"
        );
        assert_ne!(prepared.columns[0].flags & 128, 0);
        for value in [Some(-9007199254740993i64), None, Some(i64::MIN), Some(2)] {
            let mut body = prepared.statement_id.to_le_bytes().to_vec();
            body.push(0);
            body.extend_from_slice(&1u32.to_le_bytes());
            body.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
            if let Some(value) = value {
                body.extend_from_slice(&value.to_le_bytes());
            }
            let result = client.execute_prepared(&body).unwrap();
            if value == Some(i64::MIN) && !empty {
                let WireResponse::Err(error) = result else {
                    panic!("prepared overflow must fail")
                };
                assert_eq!(error.code, 1690);
                let WireResponse::ResultSet(warnings) = client.query("SHOW WARNINGS").unwrap()
                else {
                    panic!("prepared fold failure must preserve prior diagnostics")
                };
                assert_eq!(
                    warnings.warnings, 0,
                    "SHOW WARNINGS has no new protocol warnings"
                );
                let WireResponse::ResultSet(repeated) = client.query("SHOW WARNINGS").unwrap()
                else {
                    panic!("diagnostics must remain readable")
                };
                assert_eq!(repeated.rows, warnings.rows);
                assert_eq!(repeated.warnings, 0);
                assert_eq!(warnings.rows.len(), 1);
                assert_eq!(warnings.rows[0][0], TextValue::Bytes(b"Warning".to_vec()));
                assert_eq!(warnings.rows[0][1], TextValue::Bytes(b"1105".to_vec()));
                assert_eq!(
                    warnings.rows[0][2],
                    TextValue::Bytes(b"skip prepared plan-cache: get a TableDual plan".to_vec())
                );
                continue;
            }
            let WireResponse::ResultSet(result) = result else {
                panic!("prepared ABS must return rows/description")
            };
            let mut expected_fields = prepared.columns.clone();
            expected_fields[0].flags |= 1;
            assert_eq!(result.columns, expected_fields, "Go first Execute fields");
            assert_eq!(
                result.warnings, 1,
                "parameterized TableDual is not cacheable"
            );
            assert_eq!(
                result.rows,
                if empty {
                    vec![]
                } else {
                    vec![vec![value.map_or(TextValue::Null, |v| {
                        TextValue::Bytes(v.abs().to_string().into_bytes())
                    })]]
                }
            );
        }
        client.close_prepared(prepared.statement_id).unwrap();
    }
    let WireResponse::Err(error) = client
        .query("SELECT abs(CAST(-9223372036854775808 AS SIGNED)) AS v")
        .unwrap()
    else {
        panic!("signed ABS overflow must fail")
    };
    assert_eq!(error.code, 1690);
    let WireResponse::ResultSet(warnings) = client.query("SHOW WARNINGS").unwrap() else {
        panic!("SHOW WARNINGS must return rows")
    };
    assert!(
        warnings.rows.is_empty(),
        "Go constant-fold rejection precedes AppendError"
    );
    let WireResponse::ResultSet(recovered) = client.query("SELECT 1").unwrap() else {
        panic!("connection must recover")
    };
    assert_eq!(recovered.rows, vec![vec![TextValue::Bytes(b"1".to_vec())]]);
}

#[test]
fn pg_function_25() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/pg_function_25_libpq.py"
    );
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("function25_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-function25-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG_FUNCTION25_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env(
            "PG_FUNCTION25_RUST_BINARY",
            std::env::current_exe().unwrap(),
        )
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg_function_25_local() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    use astersql_parser_ast::SqlDialect;
    use astersql_session::runtime::ConcreteSession;
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let pg = ConcreteSession::new_with_dialect(domain, SqlDialect::PostgreSQL);
    for expression in ["nullif(7::int4,'x'::text)", "nullif('x'::text,7::int4)"] {
        for empty in [false, true] {
            let sql = format!(
                "SELECT {expression} AS v{}",
                if empty { " WHERE false" } else { "" }
            );
            assert!(
                pg.describe_result_fields(&sql).is_err(),
                "typed NULLIF equality must reject during analysis: {sql}"
            );
            assert!(
                pg.execute(&sql).is_err(),
                "typed NULLIF equality must reject before execution"
            );
        }
    }
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for function in ["coalesce", "nullif"] {
        for empty in [false, true] {
            let sql = format!(
                "SELECT {function}(CAST(? AS SIGNED),CAST(2 AS SIGNED)) AS v{}",
                if empty { " WHERE false" } else { "" }
            );
            let statement = mysql.prepare(&sql).unwrap();
            assert_eq!(statement.columns[0].column_type, 8, "formal integer result");
            assert_eq!(statement.columns[0].decimals, 0);
            for value in [Some(7i64), None, Some(2), Some(-2147483648)] {
                let mut body = statement.statement_id.to_le_bytes().to_vec();
                body.push(0);
                body.extend_from_slice(&1u32.to_le_bytes());
                body.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
                if let Some(value) = value {
                    body.extend_from_slice(&value.to_le_bytes());
                }
                let WireResponse::ResultSet(result) = mysql.execute_prepared(&body).unwrap() else {
                    panic!("conditional execution must succeed")
                };
                assert_eq!(result.columns, statement.columns, "fixed prepared identity");
                let expected = if function == "coalesce" {
                    value.or(Some(2))
                } else {
                    value.filter(|v| *v != 2)
                };
                assert_eq!(
                    result.rows,
                    if empty {
                        vec![]
                    } else {
                        vec![vec![expected.map_or(TextValue::Null, |v| {
                            TextValue::Bytes(v.to_string().into_bytes())
                        })]]
                    }
                );
            }
            mysql.close_prepared(statement.statement_id).unwrap();
            let WireResponse::ResultSet(result) = mysql
                .query(&format!(
                    "SELECT {function}(CAST(7 AS SIGNED),CAST(2 AS SIGNED)) AS v{}",
                    if empty { " WHERE false" } else { "" }
                ))
                .unwrap()
            else {
                panic!("conditional query must succeed")
            };
            assert_eq!(result.columns[0].column_type, 8);
            assert_eq!(result.rows.len(), usize::from(!empty));
        }
    }
}

#[test]
fn pg_function_25_pg_type() {
    use astersql_parser_ast::SqlDialect;
    use astersql_session::runtime::ConcreteSession;
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let pg = ConcreteSession::new_with_dialect(domain, SqlDialect::PostgreSQL);
    for expression in ["nullif(7::int4,'x'::text)", "nullif('x'::text,7::int4)"] {
        for empty in [false, true] {
            let sql = format!(
                "SELECT {expression} AS v{}",
                if empty { " WHERE false" } else { "" }
            );
            assert!(
                pg.describe_result_fields(&sql).is_err(),
                "typed NULLIF equality must reject during analysis: {sql}"
            );
            assert!(
                pg.execute(&sql).is_err(),
                "typed NULLIF equality must reject before execution"
            );
        }
    }
}

#[test]
fn pg_function_25_mysql_filter() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for function in ["coalesce", "nullif"] {
        for expression in [
            format!("{function}(CAST(7 AS SIGNED),CAST(2 AS SIGNED))"),
            format!("{function}(NULL,10/0)"),
        ] {
            let WireResponse::ResultSet(result) = mysql
                .query(&format!("SELECT {expression} AS v WHERE false"))
                .unwrap()
            else {
                panic!("empty conditional result")
            };
            assert!(
                result.rows.is_empty(),
                "selection precedes evaluation: {expression}"
            );
        }
    }
}

#[test]
fn pg_function_25_mysql_semantics() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for (sql, value, warnings) in [
        ("SELECT coalesce(7,10/0) AS v", Some("7"), 0),
        ("SELECT coalesce(NULL,10/0) AS v", None, 1),
        ("SELECT nullif(7,10/0) AS v", Some("7"), 1),
        (
            "SELECT nullif('01' COLLATE utf8mb4_bin,'1') AS v",
            Some("01"),
            0,
        ),
    ] {
        let WireResponse::ResultSet(result) = mysql.query(sql).unwrap() else {
            panic!("conditional SQL must return a result")
        };
        assert_eq!(
            result.rows,
            vec![vec![value.map_or(TextValue::Null, |v| TextValue::Bytes(
                v.as_bytes().to_vec()
            ))]],
            "{sql}"
        );
        assert_eq!(result.warnings, warnings, "{sql}");
        if warnings != 0 {
            let WireResponse::ResultSet(rows) = mysql.query("SHOW WARNINGS").unwrap() else {
                panic!("warning result")
            };
            assert_eq!(
                rows.rows,
                vec![vec![
                    TextValue::Bytes(b"Warning".to_vec()),
                    TextValue::Bytes(b"1365".to_vec()),
                    TextValue::Bytes(b"Division by 0".to_vec())
                ]]
            );
        }
    }
    let WireResponse::ResultSet(empty) = mysql
        .query("SELECT nullif(1,abs(CAST(-9223372036854775808 AS SIGNED))) AS v WHERE false")
        .unwrap()
    else {
        panic!("empty conditional result")
    };
    assert!(empty.rows.is_empty());
    assert_eq!(empty.warnings, 0);
    mysql.query("CREATE DATABASE function25_recover").unwrap();
    struct DatabaseCleanup(crate::mysql_compat_test_support::MysqlTestClient);
    impl Drop for DatabaseCleanup {
        fn drop(&mut self) {
            let _ = self.0.query("DROP DATABASE IF EXISTS function25_recover");
        }
    }
    let _cleanup = DatabaseCleanup(server.connect_root(0, None).unwrap());
    mysql.query("USE function25_recover").unwrap();
    mysql.query("CREATE TABLE t(a integer,z integer)").unwrap();
    mysql.query("INSERT INTO t VALUES(NULL,0)").unwrap();
    let statement = mysql
        .prepare("SELECT coalesce(a,10/CAST(? AS SIGNED)) AS v FROM t")
        .unwrap();
    assert_eq!(statement.columns[0].column_type, 246);
    assert_eq!(statement.columns[0].decimals, 4);
    for value in [Some(2i64), Some(0), None, Some(2)] {
        let mut body = statement.statement_id.to_le_bytes().to_vec();
        body.push(0);
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
        if let Some(value) = value {
            body.extend_from_slice(&value.to_le_bytes());
        }
        let WireResponse::ResultSet(result) = mysql.execute_prepared(&body).unwrap() else {
            panic!("typed decimal result")
        };
        let mut execution_columns = statement.columns.clone();
        execution_columns[0].flags |= 1; // Go caches the first non-NULL Execute descriptor.
        assert_eq!(result.columns, execution_columns);
        assert_eq!(
            result.rows,
            vec![vec![if value == Some(2) {
                TextValue::Bytes(b"5.0000".to_vec())
            } else {
                TextValue::Null
            }]]
        );
    }
    mysql.close_prepared(statement.statement_id).unwrap();
    let WireResponse::ResultSet(result) =
        mysql.query("SELECT coalesce(a,10/z) AS v FROM t").unwrap()
    else {
        panic!("row conditional result")
    };
    assert_eq!(result.columns[0].column_type, 246);
    assert_eq!(result.warnings, 1);
    mysql.query("DROP DATABASE function25_recover").unwrap();
}

#[test]
fn pg_function_26() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/pg_function_26_libpq.py"
    );
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("function26_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-function26-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG_FUNCTION26_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env(
            "PG_FUNCTION26_RUST_BINARY",
            std::env::current_exe().unwrap(),
        )
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg_function_26_pg_special_syntax() {
    use astersql_parser_ast::SqlDialect;
    use astersql_session::runtime::ConcreteSession;
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let pg = ConcreteSession::new_with_dialect(domain, SqlDialect::PostgreSQL);
    for name in ["greatest", "least"] {
        for empty in [false, true] {
            let suffix = if empty { " WHERE false" } else { "" };
            let qualified = format!("SELECT pg_catalog.{name}(1::int4,2::int4) AS v{suffix}");
            assert!(
                pg.describe_result_fields(&qualified).is_err(),
                "qualified special syntax must be an ordinary function: {qualified}"
            );
            assert!(
                pg.execute(&qualified).is_err(),
                "qualified special syntax must reject: {qualified}"
            );
            let ordinary = format!("SELECT {name}(1::int4,2::int4) AS v{suffix}");
            assert!(pg.describe_result_fields(&ordinary).is_ok());
            let mut result = pg.execute(&ordinary).unwrap();
            let row = result[0].next_row().unwrap();
            assert_eq!(row.is_some(), !empty);
            if let Some(row) = row {
                assert_eq!(row, vec![if name == "greatest" { "2" } else { "1" }]);
            }
        }
    }
}

#[test]
fn pg_function_26_mysql_filter() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for expression in ["concat('a',NULL,'b')", "greatest(2,10)", "least(2,10)"] {
        for empty in [false, true] {
            let sql = format!(
                "SELECT {expression} AS v{}",
                if empty { " WHERE false" } else { "" }
            );
            let WireResponse::ResultSet(result) = mysql.query(&sql).unwrap() else {
                panic!("function query must succeed")
            };
            assert_eq!(result.rows.len(), usize::from(!empty), "{sql}");
        }
    }
    for expression in [
        "concat(CAST(? AS CHAR),'b')",
        "greatest(CAST(? AS SIGNED),7)",
        "least(CAST(? AS SIGNED),7)",
    ] {
        for empty in [false, true] {
            let sql = format!(
                "SELECT {expression} AS v{}",
                if empty { " WHERE false" } else { "" }
            );
            let statement = mysql.prepare(&sql).unwrap();
            for value in [Some(2i64), None, Some(10)] {
                let mut body = statement.statement_id.to_le_bytes().to_vec();
                body.push(0);
                body.extend_from_slice(&1u32.to_le_bytes());
                body.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
                if let Some(value) = value {
                    body.extend_from_slice(&value.to_le_bytes());
                }
                let WireResponse::ResultSet(result) = mysql.execute_prepared(&body).unwrap() else {
                    panic!("function execute must succeed")
                };
                assert_eq!(result.rows.len(), usize::from(!empty), "{sql}");
            }
            mysql.close_prepared(statement.statement_id).unwrap();
        }
    }
}

#[test]
fn pg_function_26_mysql_arity_diagnostics() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    assert!(astersql_session::runtime::SplitSQLStatements("SELECT 1; SELECT concat()").is_err());
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for (name, args) in [
        ("concat", ""),
        ("greatest", ""),
        ("greatest", "7"),
        ("least", ""),
        ("least", "7"),
    ] {
        for prepare in [false, true] {
            let sql = format!("SELECT {name}({args}) AS v WHERE false");
            if prepare {
                assert!(mysql.prepare(&sql).is_err());
            } else {
                let WireResponse::Err(error) = mysql.query(&sql).unwrap() else {
                    panic!("arity must reject before a result")
                };
                assert_eq!(error.code, 1582);
                assert_eq!(error.sql_state, Some(*b"42000"));
            }
            // COM_QUERY retains the error; Go PrepareStmt returns parse errors
            // before ExecuteStmt appends statement diagnostics.
            for _ in 0..2 {
                let WireResponse::ResultSet(result) = mysql.query("SHOW WARNINGS").unwrap() else {
                    panic!("diagnostics must be queryable")
                };
                assert_eq!(
                    result.rows,
                    if prepare {
                        Vec::new()
                    } else {
                        vec![vec![
                        TextValue::Bytes(b"Error".to_vec()),
                        TextValue::Bytes(b"1582".to_vec()),
                        TextValue::Bytes(
                            format!(
                                "Incorrect parameter count in the call to native function '{name}'"
                            )
                            .into_bytes()
                        )
                    ]]
                    },
                    "{sql}/prepare={prepare}"
                );
            }
            let WireResponse::ResultSet(result) = mysql.query("SELECT 1 AS v").unwrap() else {
                panic!("connection recovery")
            };
            assert_eq!(result.rows, vec![vec![TextValue::Bytes(b"1".to_vec())]]);
            let WireResponse::ResultSet(result) = mysql.query("SHOW WARNINGS").unwrap() else {
                panic!("cleared diagnostics")
            };
            assert!(result.rows.is_empty());
        }
    }
}

#[test]
fn pg_function_27() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/pg_function_27_libpq.py"
    );
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("function27_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg-function27-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG_FUNCTION27_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
    let mut child = Client(
        Command::new("python3")
            .arg(script)
            .args([
                pg.port().to_string(),
                database.clone(),
                evidence.display().to_string(),
                mysql_address.port().to_string(),
            ])
            .env(
                "PG_FUNCTION27_RUST_BINARY",
                std::env::current_exe().unwrap(),
            )
            .env(
                "PG_FUNCTION27_BUILD_INFO",
                astersql_util_printer::GetTiDBInfo(),
            )
            .env("PG_FUNCTION27_CHECKPOINT", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("Python3 required"),
    );
    use std::io::BufRead;
    let mut middle = false;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG_FUNCTION27_MID" {
            assert_eq!(
                crate::pg_extended_test::scalar_mysql_check(&mut mysql),
                baseline
            );
            middle = true;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    drop(child);
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    assert!(middle, "client midpoint missing");
    assert!(status.success(), "exclusive-function client matrix failed");
}

#[test]
fn pg_function_27_mysql_arity_diagnostics() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    assert!(astersql_session::runtime::SplitSQLStatements("SELECT 1; SELECT ifnull()").is_err());
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for (name, args) in [
        ("ifnull", ""),
        ("ifnull", "1"),
        ("ifnull", "1,2,3"),
        ("date_format", "'2026-01-02'"),
        ("json_extract", "'{}'"),
        ("tidb_version", "NULL"),
    ] {
        for prepare in [false, true] {
            let sql = format!("SELECT {name}({args}) AS v WHERE false");
            if prepare {
                assert!(mysql.prepare(&sql).is_err());
            } else {
                let WireResponse::Err(error) = mysql.query(&sql).unwrap() else {
                    panic!("arity must reject before a result")
                };
                assert_eq!(error.code, 1582);
                assert_eq!(error.sql_state, Some(*b"42000"));
            }
            // COM_QUERY retains the error; Go PrepareStmt returns parse errors
            // before ExecuteStmt appends statement diagnostics.
            for _ in 0..2 {
                let WireResponse::ResultSet(result) = mysql.query("SHOW WARNINGS").unwrap() else {
                    panic!("diagnostics must be queryable")
                };
                assert_eq!(
                    result.rows,
                    if prepare {
                        Vec::new()
                    } else {
                        vec![vec![
                            TextValue::Bytes(b"Error".to_vec()),
                            TextValue::Bytes(b"1582".to_vec()),
                            TextValue::Bytes(
                                format!(
                                    "Incorrect parameter count in the call to native function '{}'",
                                    if name == "ifnull" { "IFNULL" } else { name }
                                )
                                .into_bytes(),
                            ),
                        ]]
                    },
                    "{sql}/prepare={prepare}"
                );
            }
            let WireResponse::ResultSet(result) = mysql.query("SELECT 1 AS v").unwrap() else {
                panic!("connection recovery")
            };
            assert_eq!(result.rows, vec![vec![TextValue::Bytes(b"1".to_vec())]]);
            let WireResponse::ResultSet(result) = mysql.query("SHOW WARNINGS").unwrap() else {
                panic!("cleared diagnostics")
            };
            assert!(result.rows.is_empty());
        }
    }
}

#[test]
fn pg_function_27_json_errors() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for (expression, code, state) in [
        ("JSON_EXTRACT('bad','$.a')", 3140, *b"22032"),
        ("JSON_EXTRACT('{}','$InvalidPath')", 3143, *b"42000"),
        ("JSON_EXTRACT('{}','$InvalidPath',NULL)", 3143, *b"42000"),
        (
            "JSON_EXTRACT('{\"a\":1}','$.a','$InvalidPath')",
            3143,
            *b"42000",
        ),
    ] {
        let sql = format!("SELECT {expression} AS v");
        let WireResponse::Err(error) = mysql.query(&sql).unwrap() else {
            panic!("JSON must reject invalid input before returning a value: {sql}")
        };
        assert_eq!(error.code, code, "{sql}: {error:?}");
        assert_eq!(error.sql_state, Some(state), "{sql}");
        assert!(!error.message.is_empty());
        for _ in 0..2 {
            let WireResponse::ResultSet(warnings) = mysql.query("SHOW WARNINGS").unwrap() else {
                panic!("JSON diagnostics")
            };
            // Go's constant JSON execution errors precede AppendError.
            assert!(warnings.rows.is_empty(), "{sql}: {:?}", warnings.rows);
        }
        let WireResponse::ResultSet(result) = mysql.query("SELECT 1 AS v").unwrap() else {
            panic!("JSON error recovery")
        };
        assert_eq!(result.rows, vec![vec![TextValue::Bytes(b"1".to_vec())]]);
    }
}

#[test]
fn pg_function_27_json_input_type() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for input in ["1", "1.5", "CAST('1' AS SIGNED)"] {
        for empty in [false, true] {
            let sql = format!(
                "SELECT JSON_EXTRACT({input},'$') AS v{}",
                if empty { " WHERE false" } else { "" }
            );
            let WireResponse::Err(error) = mysql.query(&sql).unwrap() else {
                panic!("Go rejects a numeric JSON document: {sql}")
            };
            assert_eq!(error.code, 3146, "{sql}: {error:?}");
            assert_eq!(error.sql_state, Some(*b"22032"));
            assert!(
                mysql.prepare(&sql).is_err(),
                "Go getFunction must reject document type"
            );
            let WireResponse::ResultSet(result) = mysql.query("SELECT 1 AS v").unwrap() else {
                panic!("recovery")
            };
            assert_eq!(result.rows, vec![vec![TextValue::Bytes(b"1".to_vec())]]);
        }
    }
}

#[test]
fn pg_function_27_parser_locations() {
    use astersql_parser_ast::Node;
    struct Locations(Vec<(String, i32)>);
    impl astersql_parser_ast::Visitor for Locations {
        fn enter(&mut self, n: &dyn astersql_parser_ast::Node) -> bool {
            if let Some(e) = n.as_any().downcast_ref::<astersql_parser_ast::ExprNode>() {
                if let astersql_parser_ast::ExprKind::Function { FnName, .. } = &e.Kind {
                    self.0.push((FnName.L.clone(), e.OriginTextPosition));
                }
            }
            false
        }
        fn leave(&mut self, _: &dyn astersql_parser_ast::Node) -> bool {
            true
        }
    }
    let sql = "INSERT INTO function27_guard VALUES(ifnull(1,2))";
    let (statements, _) =
        astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL)
            .ParseSQL(sql, &[])
            .unwrap();
    let mut locations = Locations(Vec::new());
    for s in statements {
        s.accept(&mut locations);
    }
    assert!(
        locations
            .0
            .iter()
            .any(|(kind, pos)| kind == "ifnull" && *pos == sql.find("ifnull").unwrap() as i32)
    );
}

#[test]
fn pg_function_27_date_projection_recovery() {
    use crate::mysql_compat_test_support::{MysqlCompatServer, TextValue, WireResponse};
    let server = MysqlCompatServer::start().unwrap();
    let mut mysql = server.connect_root(0, None).unwrap();
    for sql in [
        "SELECT DATE_FORMAT('2026-01-02','%Y-%m-%d') AS v",
        "SELECT 1 AS v",
    ] {
        let response = mysql.query(sql).unwrap();
        let WireResponse::ResultSet(result) = response else {
            panic!("{sql}: {response:?}")
        };
        assert_eq!(
            result.rows,
            vec![vec![TextValue::Bytes(if sql.contains("DATE_FORMAT") {
                b"2026-01-02".to_vec()
            } else {
                b"1".to_vec()
            })]]
        );
    }
}

#[test]
fn pg08_01_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_01_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0801_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-01-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_01_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_01_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 62);
    assert_eq!(summary["passed"], 62);
    assert_eq!(summary["unique"], 62);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_02_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_02_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0802_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-02-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_02_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_02_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 80);
    assert_eq!(summary["passed"], 80);
    assert_eq!(summary["unique"], 80);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_03_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_03_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0803_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-03-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_03_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_03_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 100);
    assert_eq!(summary["passed"], 100);
    assert_eq!(summary["unique"], 100);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_04_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_04_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0804_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-04-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_04_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_04_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 76);
    assert_eq!(summary["passed"], 76);
    assert_eq!(summary["unique"], 76);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_05_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_05_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0805_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-05-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_05_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_05_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 92);
    assert_eq!(summary["passed"], 92);
    assert_eq!(summary["unique"], 92);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_06_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_06_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0806_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-06-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_06_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_06_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 94);
    assert_eq!(summary["passed"], 94);
    assert_eq!(summary["unique"], 94);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_07_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_07_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0807_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-07-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_07_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_07_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 78);
    assert_eq!(summary["passed"], 78);
    assert_eq!(summary["unique"], 78);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_08_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_08_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0808_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-08-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_08_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_08_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 93);
    assert_eq!(summary["passed"], 93);
    assert_eq!(summary["unique"], 93);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_09_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_09_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0809_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-09-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_09_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_09_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 95);
    assert_eq!(summary["passed"], 95);
    assert_eq!(summary["unique"], 95);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_10_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_10_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0810_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-10-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_10_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_10_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 83);
    assert_eq!(summary["passed"], 83);
    assert_eq!(summary["unique"], 83);
    assert_eq!(summary["actual"], 83);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_interval_table_dropped"], true);
}

#[test]
fn pg08_11_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_11_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0811_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-11-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_11_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_11_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 54);
    assert_eq!(summary["passed"], 54);
    assert_eq!(summary["unique"], 54);
    assert_eq!(summary["actual"], 54);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_12_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_12_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0812_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-12-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_12_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_12_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 62);
    assert_eq!(summary["passed"], 62);
    assert_eq!(summary["unique"], 62);
    assert_eq!(summary["actual"], 62);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_13_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_13_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0813_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-13-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_13_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_13_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 72);
    assert_eq!(summary["passed"], 72);
    assert_eq!(summary["unique"], 72);
    assert_eq!(summary["actual"], 72);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_14_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_14_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0814_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-14-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_14_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_14_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 74);
    assert_eq!(summary["passed"], 74);
    assert_eq!(summary["unique"], 74);
    assert_eq!(summary["actual"], 74);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_15_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_15_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0815_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-15-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_15_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_15_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 108);
    assert_eq!(summary["passed"], 108);
    assert_eq!(summary["unique"], 108);
    assert_eq!(summary["actual"], 108);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_16_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_16_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0815_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-16-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_16_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_16_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 115);
    assert_eq!(summary["passed"], 115);
    assert_eq!(summary["unique"], 115);
    assert_eq!(summary["actual"], 115);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_17_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_17_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0817_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-17-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_17_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_17_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 80);
    assert_eq!(summary["passed"], 80);
    assert_eq!(summary["unique"], 80);
    assert_eq!(summary["actual"], 80);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_18_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_18_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0818_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-18-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_18_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_18_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 98);
    assert_eq!(summary["passed"], 98);
    assert_eq!(summary["unique"], 98);
    assert_eq!(summary["actual"], 98);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_19_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_19_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0819_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-19-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_19_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_19_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 56);
    assert_eq!(summary["passed"], 56);
    assert_eq!(summary["unique"], 56);
    assert_eq!(summary["actual"], 56);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_20_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_20_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0820_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-20-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_20_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_20_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 58);
    assert_eq!(summary["passed"], 58);
    assert_eq!(summary["unique"], 58);
    assert_eq!(summary["actual"], 58);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_21_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_21_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0821_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-21-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_21_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_21_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 59);
    assert_eq!(summary["passed"], 59);
    assert_eq!(summary["unique"], 59);
    assert_eq!(summary["actual"], 59);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_22_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_22_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0822_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-22-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_22_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_22_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 64);
    assert_eq!(summary["passed"], 64);
    assert_eq!(summary["unique"], 64);
    assert_eq!(summary["actual"], 64);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_23_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_23_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0823_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-23-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_23_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_23_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 94);
    assert_eq!(summary["passed"], 94);
    assert_eq!(summary["unique"], 94);
    assert_eq!(summary["actual"], 94);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_24_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_24_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0824_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-24-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_24_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_24_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 97);
    assert_eq!(summary["passed"], 97);
    assert_eq!(summary["unique"], 97);
    assert_eq!(summary["actual"], 97);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_25_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_25_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0825_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-25-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_25_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_25_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 93);
    assert_eq!(summary["passed"], 93);
    assert_eq!(summary["unique"], 93);
    assert_eq!(summary["actual"], 93);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_26_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_26_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0826_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-26-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_26_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_26_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 93);
    assert_eq!(summary["passed"], 93);
    assert_eq!(summary["unique"], 93);
    assert_eq!(summary["actual"], 93);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_27_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_27_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0827_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-27-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_27_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_27_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 111);
    assert_eq!(summary["passed"], 111);
    assert_eq!(summary["unique"], 111);
    assert_eq!(summary["actual"], 111);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
    assert_eq!(summary["reference_table_dropped"], true);
}

#[test]
fn pg08_28_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_28_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0828_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let second_database = format!("{database}_b");
    native
        .execute(&format!("CREATE DATABASE {second_database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-28-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_28_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        assert!(
            native
                .execute(&format!("DROP DATABASE {second_database}"))
                .is_ok()
        );
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_28_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 49);
    assert_eq!(summary["passed"], 49);
    assert_eq!(summary["unique"], 49);
    assert_eq!(summary["actual"], 49);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_29_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_29_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0829_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let second_database = format!("{database}_b");
    native
        .execute(&format!("CREATE DATABASE {second_database}"))
        .unwrap();
    let role = format!("{database}_role");
    native.execute(&format!("CREATE ROLE {role}")).unwrap();
    native
        .execute(&format!("GRANT {role} TO 'root'@'%'"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-29-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_29_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        native.execute(&format!("DROP ROLE {role}")).unwrap();
        assert!(
            native
                .execute(&format!("DROP DATABASE {second_database}"))
                .is_ok()
        );
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_29_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 73);
    assert_eq!(summary["passed"], 73);
    assert_eq!(summary["unique"], 73);
    assert_eq!(summary["actual"], 73);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_30_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_30_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0830_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let second_database = format!("{database}_b");
    native
        .execute(&format!("CREATE DATABASE {second_database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-30-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_30_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        assert!(
            native
                .execute(&format!("DROP DATABASE {second_database}"))
                .is_ok()
        );
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_30_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 76);
    assert_eq!(summary["passed"], 76);
    assert_eq!(summary["unique"], 76);
    assert_eq!(summary["actual"], 76);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_31_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_31_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0831_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let second_database = format!("{database}_b");
    native
        .execute(&format!("CREATE DATABASE {second_database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-31-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_31_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        assert!(
            native
                .execute(&format!("DROP DATABASE {second_database}"))
                .is_ok()
        );
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_31_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 48);
    assert_eq!(summary["passed"], 48);
    assert_eq!(summary["unique"], 48);
    assert_eq!(summary["actual"], 48);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_32_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_32_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0832_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let second_database = format!("{database}_b");
    native
        .execute(&format!("CREATE DATABASE {second_database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-32-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_32_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        assert!(
            native
                .execute(&format!("DROP DATABASE {second_database}"))
                .is_ok()
        );
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_32_RUST_BINARY", std::env::current_exe().unwrap())
        .env(
            "PG08_32_EXPECTED_VERSION",
            format!(
                "PostgreSQL 18.0 (AsterSQL) compatibility\n{}",
                astersql_expression::tidb_version()
            ),
        )
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 47);
    assert_eq!(summary["passed"], 47);
    assert_eq!(summary["unique"], 47);
    assert_eq!(summary["actual"], 47);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_33_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_33_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0833_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-33-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_33_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_33_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 63);
    assert_eq!(summary["passed"], 63);
    assert_eq!(summary["unique"], 63);
    assert_eq!(summary["actual"], 63);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_34_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_34_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0834_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-34-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_34_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_34_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 73);
    assert_eq!(summary["passed"], 73);
    assert_eq!(summary["unique"], 73);
    assert_eq!(summary["actual"], 73);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_35_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_35_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0835_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-35-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_35_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_35_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 69);
    assert_eq!(summary["passed"], 69);
    assert_eq!(summary["unique"], 69);
    assert_eq!(summary["actual"], 69);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_36_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_36_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0836_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-36-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_36_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_36_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 79);
    assert_eq!(summary["passed"], 79);
    assert_eq!(summary["unique"], 79);
    assert_eq!(summary["actual"], 79);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_37_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_37_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0837_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg08-37-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_37_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_37_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 71);
    assert_eq!(summary["passed"], 71);
    assert_eq!(summary["unique"], 71);
    assert_eq!(summary["actual"], 71);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg08_38_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg08_38_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0838_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence_root = std::env::var_os("PG08_38_EVIDENCE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/pg08-38-evidence")
        });
    let evidence = evidence_root.join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG08_38_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG08_38_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 69);
    assert_eq!(summary["passed"], 69);
    assert_eq!(summary["unique"], 69);
    assert_eq!(summary["actual"], 69);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg09_11_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg09_11_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0911_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence_root = std::env::var_os("PG09_11_EVIDENCE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/pg09-11-evidence")
        });
    let evidence = evidence_root.join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG09_11_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG09_11_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert!(summary["expected"].as_u64().unwrap() > 60);
    assert_eq!(summary["passed"], summary["expected"]);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg09_18_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg09_18_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0918_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence_root = std::env::var_os("PG09_18_EVIDENCE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/pg09-18-evidence")
        });
    let evidence = evidence_root.join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG09_18_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    fn mysql_window_bitmap(socket: &mut TcpStream) {
        let sql = "SELECT last_value(x) OVER() AS v FROM (SELECT CAST(? AS SIGNED) AS x) t";
        let mut prepare = vec![0x16];
        prepare.extend_from_slice(sql.as_bytes());
        mysql_packet(socket, 0, &prepare);
        let header = mysql_read(socket);
        assert_eq!(header[0], 0, "{header:?}");
        let id = u32::from_le_bytes(header[1..5].try_into().unwrap());
        assert_eq!(&header[5..9], &[1, 0, 1, 0]);
        let parameter = mysql_read(socket);
        assert!(!parameter.is_empty());
        assert_eq!(mysql_read(socket)[0], 0xfe);
        fn column(packet: &[u8]) {
            let mut offset = 0;
            let mut fields = vec![];
            for _ in 0..6 {
                let len = packet[offset] as usize;
                offset += 1;
                fields.push(&packet[offset..offset + len]);
                offset += len;
            }
            assert_eq!(fields[4], b"v");
            assert_eq!(packet[offset], 12);
            assert_eq!(packet[offset + 7], 253, "native MySQL VARCHAR: {packet:?}");
            assert_eq!(&packet[offset + 1..offset + 7], &[46, 0, 5, 0, 0, 0]);
            assert_eq!(&packet[offset + 8..offset + 11], &[0, 0, 31]);
        }
        column(&mysql_read(socket));
        assert_eq!(mysql_read(socket)[0], 0xfe);
        for value in [Some(7i64), None, Some(9i64)] {
            let mut execute = vec![0x17];
            execute.extend_from_slice(&id.to_le_bytes());
            execute.push(0);
            execute.extend_from_slice(&1u32.to_le_bytes());
            execute.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
            if let Some(value) = value {
                execute.extend_from_slice(&value.to_le_bytes());
            }
            mysql_packet(socket, 0, &execute);
            assert_eq!(mysql_read(socket), vec![1]);
            column(&mysql_read(socket));
            assert_eq!(mysql_read(socket)[0], 0xfe);
            let row = mysql_read(socket);
            let mut expected = vec![0, if value.is_none() { 4 } else { 0 }];
            if let Some(value) = value {
                let text = value.to_string();
                expected.push(text.len() as u8);
                expected.extend_from_slice(text.as_bytes());
            }
            assert_eq!(row, expected, "raw binary NULL bitmap and payload");
            assert_eq!(mysql_read(socket)[0], 0xfe);
            println!("pg09_18 MySQL binary row={row:?}");
        }
        let mut close = vec![0x19];
        close.extend_from_slice(&id.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    mysql_window_bitmap(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG09_18_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_window_bitmap(&mut mysql);
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 351);
    assert_eq!(summary["attempted"], 351);
    assert_eq!(summary["unique"], 351);
    assert_eq!(summary["passed"], summary["expected"]);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg09_22_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg09_22_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0922_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence_root = std::env::var_os("PG09_22_EVIDENCE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/pg09-22-evidence")
        });
    let evidence = evidence_root.join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG09_22_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    fn mysql_ordered_control_bitmap(socket: &mut TcpStream) {
        let sql = "SELECT CAST(? AS SIGNED) AS v";
        let mut prepare = vec![0x16];
        prepare.extend_from_slice(sql.as_bytes());
        mysql_packet(socket, 0, &prepare);
        let header = mysql_read(socket);
        assert_eq!(header[0], 0, "{header:?}");
        let id = u32::from_le_bytes(header[1..5].try_into().unwrap());
        assert_eq!(&header[5..9], &[1, 0, 1, 0]);
        let parameter = mysql_read(socket);
        assert!(!parameter.is_empty());
        assert_eq!(mysql_read(socket)[0], 0xfe);
        fn column(packet: &[u8], prepared: bool) {
            let mut offset = 0;
            let mut fields = vec![];
            for _ in 0..6 {
                let len = packet[offset] as usize;
                offset += 1;
                fields.push(&packet[offset..offset + len]);
                offset += len;
            }
            assert_eq!(fields[4], b"v");
            assert_eq!(packet[offset], 12);
            assert_eq!(packet[offset + 7], 253, "native MySQL VARCHAR: {packet:?}");
            assert_eq!(
                &packet[offset + 1..offset + 7],
                if prepared {
                    &[46, 0, 5, 0, 0, 0]
                } else {
                    &[45, 0, 0, 4, 0, 0]
                }
            );
            assert_eq!(
                &packet[offset + 8..offset + 11],
                if prepared { &[0, 0, 31] } else { &[0, 0, 0] }
            );
        }
        column(&mysql_read(socket), true);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        for value in [Some(7i64), None, Some(9i64)] {
            let mut execute = vec![0x17];
            execute.extend_from_slice(&id.to_le_bytes());
            execute.push(0);
            execute.extend_from_slice(&1u32.to_le_bytes());
            execute.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
            if let Some(value) = value {
                execute.extend_from_slice(&value.to_le_bytes());
            }
            mysql_packet(socket, 0, &execute);
            assert_eq!(mysql_read(socket), vec![1]);
            column(&mysql_read(socket), false);
            assert_eq!(mysql_read(socket)[0], 0xfe);
            let row = mysql_read(socket);
            let mut expected = vec![0, if value.is_none() { 4 } else { 0 }];
            if let Some(value) = value {
                let text = value.to_string();
                expected.push(text.len() as u8);
                expected.extend_from_slice(text.as_bytes());
            }
            assert_eq!(row, expected, "raw binary NULL bitmap and payload");
            assert_eq!(mysql_read(socket)[0], 0xfe);
            println!("pg09_22 MySQL binary row={row:?}");
        }
        let mut close = vec![0x19];
        close.extend_from_slice(&id.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    mysql_ordered_control_bitmap(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG09_22_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_ordered_control_bitmap(&mut mysql);
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 589);
    assert_eq!(summary["attempted"], 589);
    assert_eq!(summary["unique"], 589);
    assert_eq!(summary["passed"], summary["expected"]);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg09_30_clients() {
    // This self-check runs before any reference connection is needed.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg09_30_libpq.py");
    assert!(
        Command::new("python3")
            .args([script, "--self-test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg0930_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let evidence_root = std::env::var_os("PG09_30_EVIDENCE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/pg09-30-evidence")
        });
    let evidence = evidence_root.join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG09_30_EVIDENCE={}", evidence.display());
    let database_dropped = std::cell::Cell::new(false);
    let cleanup = Cleanup(|| {
        server.close();
        database_dropped.set(native.execute(&format!("DROP DATABASE {database}")).is_ok());
        let record = serde_json::json!({
            "database_dropped": database_dropped.get(),
            "postgres_port_closed": TcpStream::connect(pg).is_err(),
            "mysql_port_closed": TcpStream::connect(mysql_address).is_err(),
        });
        let _ = std::fs::write(evidence.with_extension("cleanup.json"), record.to_string());
    });
    let mut mysql = TcpStream::connect(mysql_address).unwrap();
    mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut mysql);
    fn mysql_srf_control_bitmap(socket: &mut TcpStream) {
        let sql = "SELECT CAST(? AS SIGNED) AS v";
        let mut prepare = vec![0x16];
        prepare.extend_from_slice(sql.as_bytes());
        mysql_packet(socket, 0, &prepare);
        let header = mysql_read(socket);
        assert_eq!(header[0], 0, "{header:?}");
        let id = u32::from_le_bytes(header[1..5].try_into().unwrap());
        assert_eq!(&header[5..9], &[1, 0, 1, 0]);
        let parameter = mysql_read(socket);
        assert!(!parameter.is_empty());
        assert_eq!(mysql_read(socket)[0], 0xfe);
        fn column(packet: &[u8], prepared: bool) {
            let mut offset = 0;
            let mut fields = vec![];
            for _ in 0..6 {
                let len = packet[offset] as usize;
                offset += 1;
                fields.push(&packet[offset..offset + len]);
                offset += len;
            }
            assert_eq!(fields[4], b"v");
            assert_eq!(packet[offset], 12);
            assert_eq!(packet[offset + 7], 253, "native MySQL VARCHAR: {packet:?}");
            assert_eq!(
                &packet[offset + 1..offset + 7],
                if prepared {
                    &[46, 0, 5, 0, 0, 0]
                } else {
                    &[45, 0, 0, 4, 0, 0]
                }
            );
            assert_eq!(
                &packet[offset + 8..offset + 11],
                if prepared { &[0, 0, 31] } else { &[0, 0, 0] }
            );
        }
        column(&mysql_read(socket), true);
        assert_eq!(mysql_read(socket)[0], 0xfe);
        for value in [Some(7i64), None, Some(9i64)] {
            let mut execute = vec![0x17];
            execute.extend_from_slice(&id.to_le_bytes());
            execute.push(0);
            execute.extend_from_slice(&1u32.to_le_bytes());
            execute.extend_from_slice(&[u8::from(value.is_none()), 1, 8, 0]);
            if let Some(value) = value {
                execute.extend_from_slice(&value.to_le_bytes());
            }
            mysql_packet(socket, 0, &execute);
            assert_eq!(mysql_read(socket), vec![1]);
            column(&mysql_read(socket), false);
            assert_eq!(mysql_read(socket)[0], 0xfe);
            let row = mysql_read(socket);
            let mut expected = vec![0, if value.is_none() { 4 } else { 0 }];
            if let Some(value) = value {
                let text = value.to_string();
                expected.push(text.len() as u8);
                expected.extend_from_slice(text.as_bytes());
            }
            assert_eq!(row, expected, "raw binary NULL bitmap and payload");
            assert_eq!(mysql_read(socket)[0], 0xfe);
            println!("pg09_30 MySQL binary row={row:?}");
        }
        let mut close = vec![0x19];
        close.extend_from_slice(&id.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    mysql_srf_control_bitmap(&mut mysql);
    let baseline = crate::pg_extended_test::scalar_mysql_check(&mut mysql);
    // output() reaps the child before server/database guards run on any assertion.
    let output = Command::new("python3")
        .arg(script)
        .args([
            pg.port().to_string(),
            database.clone(),
            evidence.display().to_string(),
            mysql_address.port().to_string(),
        ])
        .env("PG09_30_RUST_BINARY", std::env::current_exe().unwrap())
        .output()
        .expect("Python3 required");
    assert_eq!(
        crate::pg_extended_test::scalar_mysql_check(&mut mysql),
        baseline
    );
    mysql_srf_control_bitmap(&mut mysql);
    mysql_packet(&mut mysql, 0, &[0x01]);
    drop(mysql);
    drop(cleanup);
    assert!(database_dropped.get(), "test database leaked");
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(
        TcpStream::connect(mysql_address).is_err(),
        "MySQL listener leaked"
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["expected"], 342);
    assert_eq!(summary["attempted"], 342);
    assert_eq!(summary["unique"], 342);
    assert_eq!(summary["passed"], summary["expected"]);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["negative_self_checks"], 3);
    assert_eq!(summary["reference_database_dropped"], true);
    assert_eq!(summary["connections_closed"], true);
}

#[test]
fn pg10_15_competition() {
    for key in ["PG10_TARGET_DSN", "PG18_REFERENCE_DSN", "PG10_MYSQL_PORT"] {
        assert!(
            std::env::var_os(key).is_some(),
            "{key} is required (no skip)"
        );
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg10-15-evidence")
        .join(format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let storage = std::env::var_os("PG10_STORAGE_EVIDENCE")
        .expect("PG10_STORAGE_EVIDENCE must identify the real TiKV server build");
    std::fs::copy(storage, evidence.join("storage-build.json")).unwrap();
    println!("PG10_15_EVIDENCE_DIR={}", evidence.display());
    let output = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_15_libpq.py"))
        .arg(&evidence)
        .output()
        .expect("python3/libpq are required");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "libpq competition failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 128);
    for side in ["reference", "target", "database"] {
        assert_eq!(summary["cleanup"][side], true);
    }
}

#[test]
fn pg10_16_competition() {
    for key in ["PG10_TARGET_DSN", "PG18_REFERENCE_DSN", "PG10_MYSQL_PORT"] {
        assert!(
            std::env::var_os(key).is_some(),
            "{key} is required (no skip)"
        );
    }
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg10-16-evidence")
        .join(format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let storage = std::env::var_os("PG10_STORAGE_EVIDENCE")
        .expect("PG10_STORAGE_EVIDENCE must identify the real TiKV server build");
    std::fs::copy(storage, evidence.join("storage-build.json")).unwrap();
    println!("PG10_16_EVIDENCE_DIR={}", evidence.display());
    let output = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_16_libpq.py"))
        .arg(&evidence)
        .output()
        .expect("python3/libpq are required");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "libpq competition failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 256);
    for side in ["reference", "target", "database"] {
        assert_eq!(summary["cleanup"][side], true);
    }
}

#[test]
fn pg10_28_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg10_28_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg10-28-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG10_28_EVIDENCE_DIR={}", evidence.display());
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    let result = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_28_libpq.py"))
        .args([
            evidence.display().to_string(),
            pg.port().to_string(),
            database.clone(),
            mysql.port().to_string(),
        ])
        .output();
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(TcpStream::connect(mysql).is_err(), "MySQL listener leaked");
    let output = result.expect("python3/libpq required");
    std::fs::write(
        evidence.join("client-exit-code.txt"),
        output.status.code().unwrap_or(-1).to_string(),
    )
    .unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 252);
}

#[test]
fn pg10_29_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg10_29_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg10-29-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG10_29_EVIDENCE_DIR={}", evidence.display());
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    let result = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_29_libpq.py"))
        .args([
            evidence.display().to_string(),
            pg.port().to_string(),
            database.clone(),
            mysql.port().to_string(),
        ])
        .output();
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(TcpStream::connect(mysql).is_err(), "MySQL listener leaked");
    let output = result.expect("python3/libpq required");
    std::fs::write(
        evidence.join("client-exit-code.txt"),
        output.status.code().unwrap_or(-1).to_string(),
    )
    .unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 348);
    assert_eq!(summary["mysql_cases"], 4);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["target"], true);
    assert_eq!(summary["cleanup"]["pg_connections"], 4);
    assert_eq!(summary["cleanup"]["mysql_connections"], 2);
}

#[test]
fn pg10_30_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg10_30_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/pg10-30-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG10_30_EVIDENCE_DIR={}", evidence.display());
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    let result = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_30_libpq.py"))
        .args([
            evidence.display().to_string(),
            pg.port().to_string(),
            database.clone(),
            mysql.port().to_string(),
        ])
        .output();
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(TcpStream::connect(mysql).is_err(), "MySQL listener leaked");
    let output = result.expect("python3/libpq required");
    std::fs::write(
        evidence.join("client-exit-code.txt"),
        output.status.code().unwrap_or(-1).to_string(),
    )
    .unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 532);
    assert_eq!(summary["mysql_cases"], 4);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["target"], true);
    assert_eq!(summary["cleanup"]["pg_connections"], 4);
    assert_eq!(summary["cleanup"]["mysql_connections"], 2);
}

#[test]
fn pg10_31_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg10_31_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/pg10-31-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG10_31_EVIDENCE_DIR={}", evidence.display());
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    let result = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_31_libpq.py"))
        .args([
            evidence.display().to_string(),
            pg.port().to_string(),
            database.clone(),
            mysql.port().to_string(),
        ])
        .output();
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(TcpStream::connect(mysql).is_err(), "MySQL listener leaked");
    let output = result.expect("python3/libpq required");
    std::fs::write(
        evidence.join("client-exit-code.txt"),
        output.status.code().unwrap_or(-1).to_string(),
    )
    .unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 308);
    assert_eq!(summary["mysql_cases"], 2);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["target"], true);
    assert_eq!(summary["cleanup"]["pg_connections"], 4);
    assert_eq!(summary["cleanup"]["mysql_connections"], 2);
}

#[test]
fn pg10_32_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg10_32_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/pg10-32-evidence")
        .join(&database);
    std::fs::create_dir_all(&evidence).unwrap();
    println!("PG10_32_EVIDENCE_DIR={}", evidence.display());
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    std::fs::write(evidence.join("aster-head.txt"), head.stdout).unwrap();
    let result = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg10_32_libpq.py"))
        .args([
            evidence.display().to_string(),
            pg.port().to_string(),
            database.clone(),
            mysql.port().to_string(),
        ])
        .output();
    server.close();
    native
        .execute(&format!("DROP DATABASE {database}"))
        .unwrap();
    assert!(TcpStream::connect(pg).is_err(), "PG listener leaked");
    assert!(TcpStream::connect(mysql).is_err(), "MySQL listener leaked");
    let output = result.expect("python3/libpq required");
    std::fs::write(
        evidence.join("client-exit-code.txt"),
        output.status.code().unwrap_or(-1).to_string(),
    )
    .unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["cases"], 164);
    assert_eq!(summary["mysql_cases"], 2);
    assert_eq!(summary["cleanup"]["reference"], true);
    assert_eq!(summary["cleanup"]["target"], true);
    assert_eq!(summary["cleanup"]["pg_connections"], 4);
    assert_eq!(summary["cleanup"]["mysql_connections"], 2);
}

#[test]
fn pg11_30() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg1130_{}_{}", std::process::id(), pg.port());
    let role = format!("pg1130_role_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    native.execute(&format!("CREATE ROLE {role}")).unwrap();
    native
        .execute(&format!("GRANT SELECT ON {database}.* TO {role}"))
        .unwrap();
    native
        .execute(&format!("GRANT {role} TO 'root'@'%'"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
        native.execute(&format!("DROP ROLE {role}")).unwrap();
    });
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-30-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG11_30_EVIDENCE={}", evidence.display());
    fn connect_mysql(addr: std::net::SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        mysql_handshake(&mut s);
        s
    }
    // Retain complete native column packets, including charset/type/flags/length/
    // decimals. They are compared to this connection's own pre-PG baseline.
    fn snapshot(s: &mut TcpStream, sql: &str) -> serde_json::Value {
        let mut packet = vec![3];
        packet.extend_from_slice(sql.as_bytes());
        mysql_packet(s, 0, &packet);
        let head = mysql_read(s);
        assert!(head[0] > 0 && head[0] < 251, "{sql}: {head:?}");
        let mut columns = vec![];
        for _ in 0..head[0] {
            columns.push(mysql_read(s));
        }
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        let mut rows = vec![];
        loop {
            let row = mysql_read(s);
            if row[0] == 0xfe && row.len() < 9 {
                assert_eq!(&row[1..3], &[0, 0]);
                break;
            }
            assert_ne!(row[0], 0xff, "{sql}: {row:?}");
            rows.push(row);
        }
        serde_json::json!({"sql":sql,"columns":columns,"rows":rows,"warnings":0})
    }
    fn prepare(s: &mut TcpStream) -> (u32, Vec<u8>) {
        let mut request = vec![0x16];
        request.extend_from_slice(b"SELECT v FROM path_mysql_doc WHERE id=?");
        mysql_packet(s, 0, &request);
        let head = mysql_read(s);
        assert_eq!(head[0], 0);
        assert_eq!(&head[5..9], &[1, 0, 1, 0]);
        let id = u32::from_le_bytes(head[1..5].try_into().unwrap());
        mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let column = mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        (id, column)
    }
    fn execute(s: &mut TcpStream, statement: &(u32, Vec<u8>), expected: i32) -> serde_json::Value {
        let mut request = vec![0x17];
        request.extend_from_slice(&statement.0.to_le_bytes());
        request.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
        request.extend_from_slice(&1_i32.to_le_bytes());
        mysql_packet(s, 0, &request);
        assert_eq!(mysql_read(s), vec![1]);
        let column = mysql_read(s);
        assert_eq!(column, statement.1);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let row = mysql_read(s);
        assert_eq!(&row[..2], &[0, 0]);
        assert_eq!(i32::from_le_bytes(row[2..6].try_into().unwrap()), expected);
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        serde_json::json!({"description_source":"COM_STMT_EXECUTE","columns":[column],"rows":[row],"warnings":0})
    }
    let mut mysql = connect_mysql(mysql_address);
    mysql_isolation(&mut mysql);
    for sql in [
        "SET autocommit=1",
        "CREATE TABLE path_mysql_doc (id INT PRIMARY KEY,v INT)",
        "INSERT INTO path_mysql_doc VALUES (1,10)",
    ] {
        mysql_query(&mut mysql, sql);
    }
    let mut observer = connect_mysql(mysql_address);
    mysql_query(&mut observer, "USE public");
    mysql_query(&mut observer, "SET autocommit=1");
    let prepared_m = prepare(&mut mysql);
    let prepared_n = prepare(&mut observer);
    let baseline_m = snapshot(&mut mysql, "SELECT id,v FROM path_mysql_doc ORDER BY id");
    let baseline_n = snapshot(&mut observer, "SELECT id,v FROM path_mysql_doc ORDER BY id");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,v FROM path_mysql_doc ORDER BY id"),
        vec![vec![Some(b"1".to_vec()), Some(b"10".to_vec())]]
    );
    let modes = "SELECT DATABASE(), @@sql_mode, @@lower_case_table_names, @@transaction_isolation";
    let mode_m = snapshot(&mut mysql, modes);
    let mode_n = snapshot(&mut observer, modes);
    let checkpoint = |m: &mut TcpStream, n: &mut TcpStream, phase: &str, expected: i32| {
        let q_m = snapshot(m, "SELECT id,v FROM path_mysql_doc ORDER BY id");
        let q_n = snapshot(n, "SELECT id,v FROM path_mysql_doc ORDER BY id");
        assert_eq!(q_m["columns"], baseline_m["columns"]);
        assert_eq!(q_n, baseline_n);
        assert_eq!(snapshot(m, modes), mode_m);
        assert_eq!(snapshot(n, modes), mode_n);
        assert_eq!(
            mysql_query(m, "SELECT id,v FROM path_mysql_doc ORDER BY id"),
            vec![vec![
                Some(b"1".to_vec()),
                Some(expected.to_string().into_bytes())
            ]]
        );
        let p_m = execute(m, &prepared_m, expected);
        let p_n = execute(n, &prepared_n, 10);
        let record = serde_json::json!({"case_id":phase,"M_query":q_m,"N_query":q_n,
            "M_prepared":p_m,"N_prepared":p_n,"M_modes":mode_m,"N_modes":mode_n});
        use std::fs::OpenOptions;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.with_extension("mysql.jsonl"))
            .unwrap();
        writeln!(file, "{record}").unwrap();
    };
    checkpoint(&mut mysql, &mut observer, "before", 10);
    mysql_query(&mut mysql, "BEGIN");
    mysql_query(&mut mysql, "UPDATE path_mysql_doc SET v=11 WHERE id=1");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            self.0.wait().unwrap();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg11_30.py"))
            .args([pg.port().to_string(), database.clone()])
            .env("PG11_MYSQL_PORT", mysql_address.port().to_string())
            .env("PG11_30_ROLE", &role)
            .env("PG11_30_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut middle = 0;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG11_30_MID" {
            checkpoint(&mut mysql, &mut observer, "during", 11);
            middle += 1;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    checkpoint(&mut mysql, &mut observer, "after", 11);
    mysql_query(&mut mysql, "ROLLBACK");
    checkpoint(&mut mysql, &mut observer, "rollback", 10);
    for (socket, statement) in [(&mut mysql, &prepared_m), (&mut observer, &prepared_n)] {
        let mut close = vec![0x19];
        close.extend_from_slice(&statement.0.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    mysql_query(&mut mysql, "DROP TABLE path_mysql_doc");
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    mysql_packet(&mut observer, 0, &[0x01]);
    assert!(status.success(), "path-session libpq differential failed");
    assert_eq!(middle, 2);
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["paired_inputs"], 1373);
    assert_eq!(summary["protocols"], 2);
    assert_eq!(summary["role_rounds"], 2);
    assert_eq!(summary["startup_defaults"], 6);
    assert_eq!(summary["negative_checks"], 18);
    for field in ["reference_database", "reference_role", "pg_connections"] {
        assert_eq!(summary["cleanup"][field], true);
    }
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
}

#[test]
fn pg11_31() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg1131_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-31-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG11_31_EVIDENCE={}", evidence.display());
    fn connect_mysql(addr: std::net::SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        mysql_handshake(&mut s);
        s
    }
    // Retain complete native column packets, including charset/type/flags/length/
    // decimals. They are compared to this connection's own pre-PG baseline.
    fn snapshot(s: &mut TcpStream, sql: &str) -> serde_json::Value {
        let mut packet = vec![3];
        packet.extend_from_slice(sql.as_bytes());
        mysql_packet(s, 0, &packet);
        let head = mysql_read(s);
        assert!(head[0] > 0 && head[0] < 251, "{sql}: {head:?}");
        let mut columns = vec![];
        for _ in 0..head[0] {
            columns.push(mysql_read(s));
        }
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        let mut rows = vec![];
        loop {
            let row = mysql_read(s);
            if row[0] == 0xfe && row.len() < 9 {
                assert_eq!(&row[1..3], &[0, 0]);
                break;
            }
            assert_ne!(row[0], 0xff, "{sql}: {row:?}");
            rows.push(row);
        }
        serde_json::json!({"sql":sql,"columns":columns,"rows":rows,"warnings":0})
    }
    fn prepare(s: &mut TcpStream) -> (u32, Vec<u8>) {
        let mut request = vec![0x16];
        request.extend_from_slice(b"SELECT c FROM name_case_mysql WHERE id=?");
        mysql_packet(s, 0, &request);
        let head = mysql_read(s);
        assert_eq!(head[0], 0);
        assert_eq!(&head[5..9], &[1, 0, 1, 0]);
        let id = u32::from_le_bytes(head[1..5].try_into().unwrap());
        mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let column = mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        (id, column)
    }
    fn execute(s: &mut TcpStream, statement: &(u32, Vec<u8>), expected: i32) -> serde_json::Value {
        let mut request = vec![0x17];
        request.extend_from_slice(&statement.0.to_le_bytes());
        request.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
        request.extend_from_slice(&1_i32.to_le_bytes());
        mysql_packet(s, 0, &request);
        assert_eq!(mysql_read(s), vec![1]);
        let column = mysql_read(s);
        assert_eq!(column, statement.1);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let row = mysql_read(s);
        assert_eq!(&row[..2], &[0, 0]);
        assert_eq!(i32::from_le_bytes(row[2..6].try_into().unwrap()), expected);
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        serde_json::json!({"description_source":"COM_STMT_EXECUTE","columns":[column],"rows":[row],"warnings":0})
    }
    let mut mysql = connect_mysql(mysql_address);
    mysql_isolation(&mut mysql);
    for sql in [
        "SET autocommit=1",
        "CREATE TABLE name_case_mysql (id INT PRIMARY KEY,c INT)",
        "INSERT INTO name_case_mysql VALUES (1,30)",
    ] {
        mysql_query(&mut mysql, sql);
    }
    let mut observer = connect_mysql(mysql_address);
    mysql_query(&mut observer, "USE public");
    mysql_query(&mut observer, "SET autocommit=1");
    let prepared_m = prepare(&mut mysql);
    let prepared_n = prepare(&mut observer);
    let baseline_m = snapshot(&mut mysql, "SELECT id,c,C FROM name_case_mysql ORDER BY id");
    let baseline_n = snapshot(
        &mut observer,
        "SELECT id,c,C FROM name_case_mysql ORDER BY id",
    );
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,c,C FROM name_case_mysql ORDER BY id"),
        vec![vec![
            Some(b"1".to_vec()),
            Some(b"30".to_vec()),
            Some(b"30".to_vec())
        ]]
    );
    let modes = "SELECT DATABASE(), @@sql_mode, @@lower_case_table_names, @@transaction_isolation";
    let mode_m = snapshot(&mut mysql, modes);
    let mode_n = snapshot(&mut observer, modes);
    let checkpoint = |m: &mut TcpStream, n: &mut TcpStream, phase: &str, expected: i32| {
        let q_m = snapshot(m, "SELECT id,c,C FROM name_case_mysql ORDER BY id");
        let q_n = snapshot(n, "SELECT id,c,C FROM name_case_mysql ORDER BY id");
        assert_eq!(q_m["columns"], baseline_m["columns"]);
        assert_eq!(q_n, baseline_n);
        assert_eq!(snapshot(m, modes), mode_m);
        assert_eq!(snapshot(n, modes), mode_n);
        assert_eq!(
            mysql_query(m, "SELECT id,c,C FROM name_case_mysql ORDER BY id"),
            vec![vec![
                Some(b"1".to_vec()),
                Some(expected.to_string().into_bytes()),
                Some(expected.to_string().into_bytes())
            ]]
        );
        let p_m = execute(m, &prepared_m, expected);
        let p_n = execute(n, &prepared_n, 30);
        let record = serde_json::json!({"case_id":phase,"M_query":q_m,"N_query":q_n,
            "M_prepared":p_m,"N_prepared":p_n,"M_modes":mode_m,"N_modes":mode_n});
        use std::fs::OpenOptions;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.with_extension("mysql.jsonl"))
            .unwrap();
        writeln!(file, "{record}").unwrap();
    };
    checkpoint(&mut mysql, &mut observer, "before", 30);
    mysql_query(&mut mysql, "BEGIN");
    mysql_query(&mut mysql, "UPDATE name_case_mysql SET c=31 WHERE id=1");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            self.0.wait().unwrap();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg11_31.py"))
            .args([pg.port().to_string(), database.clone()])
            .env("PG11_MYSQL_PORT", mysql_address.port().to_string())
            .env("PG11_31_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut middle = 0;
    let mut mode_checks = 0;
    let mut quote_expected = "";
    mysql_query(&mut mysql, "SET @name_case_saved_mode=@@SESSION.sql_mode");
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG11_31_MID" {
            checkpoint(&mut mysql, &mut observer, "during", 31);
            middle += 1;
        } else if line.starts_with("PG11_31_MODE_") {
            if line == "PG11_31_MODE_CHECK" {
                assert_eq!(
                    mysql_query(&mut mysql, "SELECT \"c\" FROM name_case_mysql"),
                    vec![vec![Some(quote_expected.as_bytes().to_vec())]]
                );
                assert_eq!(snapshot(&mut observer, modes), mode_n);
                mysql_query(&mut mysql, "SET SESSION sql_mode=@name_case_saved_mode");
                assert_eq!(snapshot(&mut mysql, modes), mode_m);
                mode_checks += 1;
                mysql_query(&mut mysql, "BEGIN");
                mysql_query(&mut mysql, "UPDATE name_case_mysql SET c=31 WHERE id=1");
            } else {
                mysql_query(&mut mysql, "ROLLBACK");
                let mode = if line.ends_with("EMPTY") {
                    ""
                } else {
                    "ANSI_QUOTES"
                };
                quote_expected = if mode.is_empty() { "c" } else { "30" };
                mysql_query(&mut mysql, &format!("SET SESSION sql_mode='{mode}'"));
                assert_eq!(
                    mysql_query(&mut mysql, "SELECT \"c\" FROM name_case_mysql"),
                    vec![vec![Some(quote_expected.as_bytes().to_vec())]]
                );
                assert_eq!(snapshot(&mut observer, modes), mode_n);
            }
        } else {
            continue;
        }
        if line.starts_with("PG11_31_MODE_") {
            let record = serde_json::json!({"case_id":line,"mode_checks":mode_checks,
                "quote_expected":quote_expected,
                "M_quote":snapshot(&mut mysql, "SELECT \"c\" FROM name_case_mysql"),
                "M_modes":snapshot(&mut mysql, modes),
                "N_modes":snapshot(&mut observer, modes)});
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(evidence.with_extension("mysql.jsonl"))
                .unwrap();
            writeln!(file, "{record}").unwrap();
        }
        child
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"continue\n")
            .unwrap();
    }
    let status = child.0.wait().unwrap();
    checkpoint(&mut mysql, &mut observer, "after", 31);
    mysql_query(&mut mysql, "ROLLBACK");
    checkpoint(&mut mysql, &mut observer, "rollback", 30);
    for (socket, statement) in [(&mut mysql, &prepared_m), (&mut observer, &prepared_n)] {
        let mut close = vec![0x19];
        close.extend_from_slice(&statement.0.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    mysql_query(&mut mysql, "DROP TABLE name_case_mysql");
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    mysql_packet(&mut observer, 0, &[0x01]);
    assert!(status.success(), "quoted-name libpq differential failed");
    assert_eq!(middle, 2);
    assert_eq!(mode_checks, 4);
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["paired_inputs"], 974);
    assert_eq!(summary["protocols"], 2);
    assert_eq!(summary["negative_checks"], 6);
    for field in ["reference_database", "pg_connections"] {
        assert_eq!(summary["cleanup"][field], true);
    }
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
}

#[test]
fn pg11_32() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg1132_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-32-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG11_32_EVIDENCE={}", evidence.display());
    fn connect_mysql(addr: std::net::SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        mysql_handshake(&mut s);
        s
    }
    // Retain complete native column packets, including charset/type/flags/length/
    // decimals. They are compared to this connection's own pre-PG baseline.
    fn snapshot(s: &mut TcpStream, sql: &str) -> serde_json::Value {
        let mut packet = vec![3];
        packet.extend_from_slice(sql.as_bytes());
        mysql_packet(s, 0, &packet);
        let head = mysql_read(s);
        assert!(head[0] > 0 && head[0] < 251, "{sql}: {head:?}");
        let mut columns = vec![];
        for _ in 0..head[0] {
            columns.push(mysql_read(s));
        }
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        let mut rows = vec![];
        loop {
            let row = mysql_read(s);
            if row[0] == 0xfe && row.len() < 9 {
                assert_eq!(&row[1..3], &[0, 0]);
                break;
            }
            assert_ne!(row[0], 0xff, "{sql}: {row:?}");
            rows.push(row);
        }
        serde_json::json!({"sql":sql,"columns":columns,"rows":rows,"warnings":0})
    }
    fn prepare(s: &mut TcpStream) -> (u32, Vec<u8>) {
        let mut request = vec![0x16];
        request.extend_from_slice(b"SELECT v FROM prep_mysql WHERE id=?");
        mysql_packet(s, 0, &request);
        let head = mysql_read(s);
        assert_eq!(head[0], 0);
        assert_eq!(&head[5..9], &[1, 0, 1, 0]);
        let id = u32::from_le_bytes(head[1..5].try_into().unwrap());
        mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let column = mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        (id, column)
    }
    fn execute(s: &mut TcpStream, statement: &(u32, Vec<u8>), expected: i32) -> serde_json::Value {
        let mut request = vec![0x17];
        request.extend_from_slice(&statement.0.to_le_bytes());
        request.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
        request.extend_from_slice(&1_i32.to_le_bytes());
        mysql_packet(s, 0, &request);
        assert_eq!(mysql_read(s), vec![1]);
        let column = mysql_read(s);
        assert_eq!(column, statement.1);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let row = mysql_read(s);
        assert_eq!(&row[..2], &[0, 0]);
        assert_eq!(i32::from_le_bytes(row[2..6].try_into().unwrap()), expected);
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        serde_json::json!({"description_source":"COM_STMT_EXECUTE","columns":[column],"rows":[row],"warnings":0})
    }
    let mut mysql = connect_mysql(mysql_address);
    mysql_isolation(&mut mysql);
    for sql in [
        "SET autocommit=1",
        "CREATE TABLE prep_mysql (id INT PRIMARY KEY,v INT)",
        "INSERT INTO prep_mysql VALUES (1,30)",
    ] {
        mysql_query(&mut mysql, sql);
    }
    let mut observer = connect_mysql(mysql_address);
    mysql_query(&mut observer, "USE public");
    mysql_query(&mut observer, "SET autocommit=1");
    let prepared_m = prepare(&mut mysql);
    let prepared_n = prepare(&mut observer);
    let baseline_m = snapshot(&mut mysql, "SELECT id,v FROM prep_mysql ORDER BY id");
    let baseline_n = snapshot(&mut observer, "SELECT id,v FROM prep_mysql ORDER BY id");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,v FROM prep_mysql ORDER BY id"),
        vec![vec![Some(b"1".to_vec()), Some(b"30".to_vec())]]
    );
    let modes = "SELECT DATABASE(), @@sql_mode, @@lower_case_table_names, @@transaction_isolation";
    let mode_m = snapshot(&mut mysql, modes);
    let mode_n = snapshot(&mut observer, modes);
    let checkpoint = |m: &mut TcpStream, n: &mut TcpStream, phase: &str, expected: i32| {
        let q_m = snapshot(m, "SELECT id,v FROM prep_mysql ORDER BY id");
        let q_n = snapshot(n, "SELECT id,v FROM prep_mysql ORDER BY id");
        assert_eq!(q_m["columns"], baseline_m["columns"]);
        assert_eq!(q_n, baseline_n);
        assert_eq!(snapshot(m, modes), mode_m);
        assert_eq!(snapshot(n, modes), mode_n);
        assert_eq!(
            mysql_query(m, "SELECT id,v FROM prep_mysql ORDER BY id"),
            vec![vec![
                Some(b"1".to_vec()),
                Some(expected.to_string().into_bytes())
            ]]
        );
        let p_m = execute(m, &prepared_m, expected);
        let p_n = execute(n, &prepared_n, 30);
        let record = serde_json::json!({"case_id":phase,"M_query":q_m,"N_query":q_n,
            "M_prepared":p_m,"N_prepared":p_n,"M_modes":mode_m,"N_modes":mode_n});
        use std::fs::OpenOptions;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.with_extension("mysql.jsonl"))
            .unwrap();
        writeln!(file, "{record}").unwrap();
    };
    checkpoint(&mut mysql, &mut observer, "before", 30);
    mysql_query(&mut mysql, "BEGIN");
    mysql_query(&mut mysql, "UPDATE prep_mysql SET v=31 WHERE id=1");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            self.0.wait().unwrap();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg11_32.py"))
            .args([pg.port().to_string(), database.clone()])
            .env("PG11_MYSQL_PORT", mysql_address.port().to_string())
            .env("PG11_32_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut middle = 0;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG11_32_MID" {
            checkpoint(&mut mysql, &mut observer, "during", 31);
            middle += 1;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    checkpoint(&mut mysql, &mut observer, "after", 31);
    mysql_query(&mut mysql, "ROLLBACK");
    checkpoint(&mut mysql, &mut observer, "rollback", 30);
    for (socket, statement) in [(&mut mysql, &prepared_m), (&mut observer, &prepared_n)] {
        let mut close = vec![0x19];
        close.extend_from_slice(&statement.0.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    mysql_query(&mut mysql, "DROP TABLE prep_mysql");
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    mysql_packet(&mut observer, 0, &[0x01]);
    assert!(status.success(), "prepared-state libpq differential failed");
    assert_eq!(middle, 2);
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert_eq!(summary["paired_inputs"], 652);
    assert_eq!(summary["scenarios"], 22);
    assert_eq!(summary["protocols"], 2);
    assert_eq!(summary["negative_checks"], 6);
    for field in ["reference_database", "pg_connections"] {
        assert_eq!(summary["cleanup"][field], true);
    }
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
}

#[test]
fn pg11_33() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg1133_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for ext in 0..2 {
        for privilege in ["none", "usage", "select", "update"] {
            let role = format!("{database}_{ext}_{privilege}");
            native.execute(&format!("CREATE ROLE {role}")).unwrap();
            native
                .execute(&format!("GRANT {role} TO 'root'@'%'"))
                .unwrap();
        }
    }
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-33-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG11_33_EVIDENCE={}", evidence.display());
    fn connect_mysql(addr: std::net::SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        mysql_handshake(&mut s);
        s
    }
    // Retain complete native column packets, including charset/type/flags/length/
    // decimals. They are compared to this connection's own pre-PG baseline.
    fn snapshot(s: &mut TcpStream, sql: &str) -> serde_json::Value {
        let mut packet = vec![3];
        packet.extend_from_slice(sql.as_bytes());
        mysql_packet(s, 0, &packet);
        let head = mysql_read(s);
        assert!(head[0] > 0 && head[0] < 251, "{sql}: {head:?}");
        let mut columns = vec![];
        for _ in 0..head[0] {
            columns.push(mysql_read(s));
        }
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        let mut rows = vec![];
        loop {
            let row = mysql_read(s);
            if row[0] == 0xfe && row.len() < 9 {
                assert_eq!(&row[1..3], &[0, 0]);
                break;
            }
            assert_ne!(row[0], 0xff, "{sql}: {row:?}");
            rows.push(row);
        }
        serde_json::json!({"sql":sql,"columns":columns,"rows":rows,"warnings":0})
    }
    fn prepare(s: &mut TcpStream) -> (u32, Vec<u8>) {
        let mut request = vec![0x16];
        request.extend_from_slice(b"SELECT v FROM prep_mysql WHERE id=?");
        mysql_packet(s, 0, &request);
        let head = mysql_read(s);
        assert_eq!(head[0], 0);
        assert_eq!(&head[5..9], &[1, 0, 1, 0]);
        let id = u32::from_le_bytes(head[1..5].try_into().unwrap());
        mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let column = mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        (id, column)
    }
    fn execute(s: &mut TcpStream, statement: &(u32, Vec<u8>), expected: i32) -> serde_json::Value {
        let mut request = vec![0x17];
        request.extend_from_slice(&statement.0.to_le_bytes());
        request.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
        request.extend_from_slice(&1_i32.to_le_bytes());
        mysql_packet(s, 0, &request);
        assert_eq!(mysql_read(s), vec![1]);
        let column = mysql_read(s);
        assert_eq!(column, statement.1);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let row = mysql_read(s);
        assert_eq!(&row[..2], &[0, 0]);
        assert_eq!(i32::from_le_bytes(row[2..6].try_into().unwrap()), expected);
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        serde_json::json!({"description_source":"COM_STMT_EXECUTE","columns":[column],"rows":[row],"warnings":0})
    }
    let mut mysql = connect_mysql(mysql_address);
    mysql_isolation(&mut mysql);
    for sql in [
        "SET autocommit=1",
        "CREATE TABLE prep_mysql (id INT PRIMARY KEY,v INT)",
        "INSERT INTO prep_mysql VALUES (1,30)",
    ] {
        mysql_query(&mut mysql, sql);
    }
    let mut observer = connect_mysql(mysql_address);
    mysql_query(&mut observer, "USE public");
    mysql_query(&mut observer, "SET autocommit=1");
    let prepared_m = prepare(&mut mysql);
    let prepared_n = prepare(&mut observer);
    let baseline_m = snapshot(&mut mysql, "SELECT id,v FROM prep_mysql ORDER BY id");
    let baseline_n = snapshot(&mut observer, "SELECT id,v FROM prep_mysql ORDER BY id");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,v FROM prep_mysql ORDER BY id"),
        vec![vec![Some(b"1".to_vec()), Some(b"30".to_vec())]]
    );
    let modes = "SELECT DATABASE(), @@sql_mode, @@lower_case_table_names, @@transaction_isolation";
    let mode_m = snapshot(&mut mysql, modes);
    let mode_n = snapshot(&mut observer, modes);
    let checkpoint = |m: &mut TcpStream, n: &mut TcpStream, phase: &str, expected: i32| {
        let q_m = snapshot(m, "SELECT id,v FROM prep_mysql ORDER BY id");
        let q_n = snapshot(n, "SELECT id,v FROM prep_mysql ORDER BY id");
        assert_eq!(q_m["columns"], baseline_m["columns"]);
        assert_eq!(q_n, baseline_n);
        assert_eq!(snapshot(m, modes), mode_m);
        assert_eq!(snapshot(n, modes), mode_n);
        assert_eq!(
            mysql_query(m, "SELECT id,v FROM prep_mysql ORDER BY id"),
            vec![vec![
                Some(b"1".to_vec()),
                Some(expected.to_string().into_bytes())
            ]]
        );
        let p_m = execute(m, &prepared_m, expected);
        let p_n = execute(n, &prepared_n, 30);
        let record = serde_json::json!({"case_id":phase,"M_query":q_m,"N_query":q_n,
            "M_prepared":p_m,"N_prepared":p_n,"M_modes":mode_m,"N_modes":mode_n,
            "native_lastval":snapshot(m,"SELECT LASTVAL(seq_native)"),
            "last_insert_id":snapshot(m,"SELECT LAST_INSERT_ID()")});
        use std::fs::OpenOptions;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.with_extension("mysql.jsonl"))
            .unwrap();
        writeln!(file, "{record}").unwrap();
    };
    mysql_query(
        &mut mysql,
        "CREATE SEQUENCE seq_native START WITH 5 NOCACHE",
    );
    assert_eq!(
        mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)"),
        vec![vec![Some(b"5".to_vec())]]
    );
    let native_value = snapshot(&mut mysql, "SELECT LASTVAL(seq_native)");
    mysql_query(
        &mut mysql,
        "CREATE TABLE seq_mysql (id BIGINT AUTO_INCREMENT PRIMARY KEY,v INT)",
    );
    mysql_query(&mut mysql, "INSERT INTO seq_mysql(v) VALUES(1)");
    let insert_id = snapshot(&mut mysql, "SELECT LAST_INSERT_ID()");
    checkpoint(&mut mysql, &mut observer, "before", 30);
    mysql_query(&mut mysql, "BEGIN");
    mysql_query(&mut mysql, "UPDATE prep_mysql SET v=31 WHERE id=1");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            self.0.wait().unwrap();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg11_33.py"))
            .args([pg.port().to_string(), database.clone()])
            .env("PG11_MYSQL_PORT", mysql_address.port().to_string())
            .env("PG11_ROLE_PREFIX", &database)
            .env("PG11_33_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut middle = 0;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG11_33_MID" {
            assert_eq!(
                snapshot(&mut mysql, "SELECT LASTVAL(seq_native)"),
                native_value
            );
            assert_eq!(snapshot(&mut mysql, "SELECT LAST_INSERT_ID()"), insert_id);
            checkpoint(&mut mysql, &mut observer, "during", 31);
            middle += 1;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    checkpoint(&mut mysql, &mut observer, "after", 31);
    mysql_query(&mut mysql, "ROLLBACK");
    checkpoint(&mut mysql, &mut observer, "rollback", 30);
    for (socket, statement) in [(&mut mysql, &prepared_m), (&mut observer, &prepared_n)] {
        let mut close = vec![0x19];
        close.extend_from_slice(&statement.0.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    assert_eq!(
        snapshot(&mut mysql, "SELECT LASTVAL(seq_native)"),
        native_value
    );
    assert_eq!(snapshot(&mut mysql, "SELECT LAST_INSERT_ID()"), insert_id);
    assert_eq!(
        mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)"),
        vec![vec![Some(b"6".to_vec())]]
    );
    mysql_query(&mut mysql, "INSERT INTO seq_mysql(v) VALUES(2)");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,v FROM seq_mysql ORDER BY id"),
        vec![
            vec![Some(b"1".to_vec()), Some(b"1".to_vec())],
            vec![Some(b"2".to_vec()), Some(b"2".to_vec())]
        ]
    );
    mysql_query(&mut mysql, "DROP SEQUENCE seq_native");
    mysql_query(&mut mysql, "DROP TABLE seq_mysql");
    mysql_query(&mut mysql, "DROP TABLE prep_mysql");
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    mysql_packet(&mut observer, 0, &[0x01]);
    assert!(status.success(), "prepared-state libpq differential failed");
    assert_eq!(middle, 2);
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert!(summary["paired_inputs"].as_u64().unwrap() >= 100);
    assert_eq!(summary["scenarios"], 26);
    assert_eq!(summary["protocols"], 2);
    assert_eq!(summary["negative_checks"], 6);
    for field in ["reference_database", "pg_connections"] {
        assert_eq!(summary["cleanup"][field], true);
    }
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
}

#[test]
fn pg11_34() {
    use std::io::BufRead;
    use std::process::Stdio;
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain, Some(0));
    let _close = CloseServer(&server);
    let pg = server.postgres_listener_addr().unwrap();
    let mysql_address = server.listener_addr().unwrap();
    let database = format!("pg1134_{}_{}", std::process::id(), pg.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        native
            .execute(&format!("DROP DATABASE {database}"))
            .unwrap();
    });
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-34-evidence")
        .join(format!("{}-{}", std::process::id(), pg.port()));
    std::fs::create_dir_all(evidence.parent().unwrap()).unwrap();
    println!("PG11_34_EVIDENCE={}", evidence.display());
    fn connect_mysql(addr: std::net::SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        mysql_handshake(&mut s);
        s
    }
    // Retain complete native column packets, including charset/type/flags/length/
    // decimals. They are compared to this connection's own pre-PG baseline.
    fn snapshot(s: &mut TcpStream, sql: &str) -> serde_json::Value {
        let mut packet = vec![3];
        packet.extend_from_slice(sql.as_bytes());
        mysql_packet(s, 0, &packet);
        let head = mysql_read(s);
        assert!(head[0] > 0 && head[0] < 251, "{sql}: {head:?}");
        let mut columns = vec![];
        for _ in 0..head[0] {
            columns.push(mysql_read(s));
        }
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        let mut rows = vec![];
        loop {
            let row = mysql_read(s);
            if row[0] == 0xfe && row.len() < 9 {
                assert_eq!(&row[1..3], &[0, 0]);
                break;
            }
            assert_ne!(row[0], 0xff, "{sql}: {row:?}");
            rows.push(row);
        }
        serde_json::json!({"sql":sql,"columns":columns,"rows":rows,"warnings":0})
    }
    fn prepare(s: &mut TcpStream) -> (u32, Vec<u8>) {
        let mut request = vec![0x16];
        request.extend_from_slice(b"SELECT v FROM prep_mysql WHERE id=?");
        mysql_packet(s, 0, &request);
        let head = mysql_read(s);
        assert_eq!(head[0], 0);
        assert_eq!(&head[5..9], &[1, 0, 1, 0]);
        let id = u32::from_le_bytes(head[1..5].try_into().unwrap());
        mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let column = mysql_read(s);
        assert_eq!(mysql_read(s)[0], 0xfe);
        (id, column)
    }
    fn execute(s: &mut TcpStream, statement: &(u32, Vec<u8>), expected: i32) -> serde_json::Value {
        let mut request = vec![0x17];
        request.extend_from_slice(&statement.0.to_le_bytes());
        request.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 3, 0]);
        request.extend_from_slice(&1_i32.to_le_bytes());
        mysql_packet(s, 0, &request);
        assert_eq!(mysql_read(s), vec![1]);
        let column = mysql_read(s);
        assert_eq!(column, statement.1);
        assert_eq!(mysql_read(s)[0], 0xfe);
        let row = mysql_read(s);
        assert_eq!(&row[..2], &[0, 0]);
        assert_eq!(i32::from_le_bytes(row[2..6].try_into().unwrap()), expected);
        let eof = mysql_read(s);
        assert_eq!(eof[0], 0xfe);
        assert_eq!(&eof[1..3], &[0, 0]);
        serde_json::json!({"description_source":"COM_STMT_EXECUTE","columns":[column],"rows":[row],"warnings":0})
    }
    let mut mysql = connect_mysql(mysql_address);
    mysql_isolation(&mut mysql);
    for sql in [
        "SET autocommit=1",
        "CREATE TABLE prep_mysql (id INT PRIMARY KEY,v INT)",
        "INSERT INTO prep_mysql VALUES (1,30)",
    ] {
        mysql_query(&mut mysql, sql);
    }
    let mut observer = connect_mysql(mysql_address);
    mysql_query(&mut observer, "USE public");
    mysql_query(&mut observer, "SET autocommit=1");
    let prepared_m = prepare(&mut mysql);
    let prepared_n = prepare(&mut observer);
    let baseline_m = snapshot(&mut mysql, "SELECT id,v FROM prep_mysql ORDER BY id");
    let baseline_n = snapshot(&mut observer, "SELECT id,v FROM prep_mysql ORDER BY id");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,v FROM prep_mysql ORDER BY id"),
        vec![vec![Some(b"1".to_vec()), Some(b"30".to_vec())]]
    );
    let modes = "SELECT DATABASE(), @@sql_mode, @@lower_case_table_names, @@transaction_isolation";
    let mode_m = snapshot(&mut mysql, modes);
    let mode_n = snapshot(&mut observer, modes);
    let checkpoint = |m: &mut TcpStream, n: &mut TcpStream, phase: &str, expected: i32| {
        let q_m = snapshot(m, "SELECT id,v FROM prep_mysql ORDER BY id");
        let q_n = snapshot(n, "SELECT id,v FROM prep_mysql ORDER BY id");
        assert_eq!(q_m["columns"], baseline_m["columns"]);
        assert_eq!(q_n, baseline_n);
        assert_eq!(snapshot(m, modes), mode_m);
        assert_eq!(snapshot(n, modes), mode_n);
        assert_eq!(
            mysql_query(m, "SELECT id,v FROM prep_mysql ORDER BY id"),
            vec![vec![
                Some(b"1".to_vec()),
                Some(expected.to_string().into_bytes())
            ]]
        );
        let p_m = execute(m, &prepared_m, expected);
        let p_n = execute(n, &prepared_n, 30);
        // Each phase exercises native explicit-high-value rebasing and NULL
        // allocation in a separate autocommit connection to this same server.
        mysql_query(
            n,
            "CREATE TABLE identity_native_probe(id BIGINT AUTO_INCREMENT PRIMARY KEY)",
        );
        mysql_query(n, "INSERT INTO identity_native_probe VALUES(900)");
        mysql_query(n, "INSERT INTO identity_native_probe VALUES(NULL)");
        assert_eq!(
            mysql_query(n, "SELECT id FROM identity_native_probe ORDER BY id"),
            vec![vec![Some(b"900".to_vec())], vec![Some(b"901".to_vec())]]
        );
        let native_identity = snapshot(n, "SELECT id FROM identity_native_probe ORDER BY id");
        mysql_query(n, "DROP TABLE identity_native_probe");
        let record = serde_json::json!({"case_id":phase,"M_query":q_m,"N_query":q_n,
            "M_prepared":p_m,"N_prepared":p_n,"M_modes":mode_m,"N_modes":mode_n,
            "native_identity":native_identity,
            "native_lastval":snapshot(m,"SELECT LASTVAL(seq_native)"),
            "last_insert_id":snapshot(m,"SELECT LAST_INSERT_ID()")});
        use std::fs::OpenOptions;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(evidence.with_extension("mysql.jsonl"))
            .unwrap();
        writeln!(file, "{record}").unwrap();
    };
    mysql_query(
        &mut mysql,
        "CREATE SEQUENCE seq_native START WITH 5 NOCACHE",
    );
    assert_eq!(
        mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)"),
        vec![vec![Some(b"5".to_vec())]]
    );
    let native_value = snapshot(&mut mysql, "SELECT LASTVAL(seq_native)");
    mysql_query(
        &mut mysql,
        "CREATE TABLE seq_mysql (id BIGINT AUTO_INCREMENT PRIMARY KEY,v INT)",
    );
    mysql_query(&mut mysql, "INSERT INTO seq_mysql(v) VALUES(1)");
    mysql_query(&mut mysql, "INSERT INTO seq_mysql(id,v) VALUES(900,9)");
    mysql_query(&mut mysql, "INSERT INTO seq_mysql(id,v) VALUES(NULL,10)");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id FROM seq_mysql ORDER BY id"),
        vec![
            vec![Some(b"1".to_vec())],
            vec![Some(b"900".to_vec())],
            vec![Some(b"901".to_vec())]
        ]
    );
    let insert_id = snapshot(&mut mysql, "SELECT LAST_INSERT_ID()");
    checkpoint(&mut mysql, &mut observer, "before", 30);
    mysql_query(&mut mysql, "BEGIN");
    mysql_query(&mut mysql, "UPDATE prep_mysql SET v=31 WHERE id=1");
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            self.0.wait().unwrap();
        }
    }
    let mut child = ChildGuard(
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg11_34.py"))
            .args([pg.port().to_string(), database.clone()])
            .env("PG11_MYSQL_PORT", mysql_address.port().to_string())
            .env("PG11_34_EVIDENCE_DIR", &evidence)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut middle = 0;
    for line in std::io::BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG11_34_MID" {
            assert_eq!(
                snapshot(&mut mysql, "SELECT LASTVAL(seq_native)"),
                native_value
            );
            assert_eq!(snapshot(&mut mysql, "SELECT LAST_INSERT_ID()"), insert_id);
            checkpoint(&mut mysql, &mut observer, "during", 31);
            middle += 1;
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
    }
    let status = child.0.wait().unwrap();
    checkpoint(&mut mysql, &mut observer, "after", 31);
    mysql_query(&mut mysql, "ROLLBACK");
    checkpoint(&mut mysql, &mut observer, "rollback", 30);
    for (socket, statement) in [(&mut mysql, &prepared_m), (&mut observer, &prepared_n)] {
        let mut close = vec![0x19];
        close.extend_from_slice(&statement.0.to_le_bytes());
        mysql_packet(socket, 0, &close);
    }
    assert_eq!(
        snapshot(&mut mysql, "SELECT LASTVAL(seq_native)"),
        native_value
    );
    assert_eq!(snapshot(&mut mysql, "SELECT LAST_INSERT_ID()"), insert_id);
    assert_eq!(
        mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)"),
        vec![vec![Some(b"6".to_vec())]]
    );
    mysql_query(&mut mysql, "INSERT INTO seq_mysql(v) VALUES(2)");
    assert_eq!(
        mysql_query(&mut mysql, "SELECT id,v FROM seq_mysql ORDER BY id"),
        vec![
            vec![Some(b"1".to_vec()), Some(b"1".to_vec())],
            vec![Some(b"900".to_vec()), Some(b"9".to_vec())],
            vec![Some(b"901".to_vec()), Some(b"10".to_vec())],
            vec![Some(b"902".to_vec()), Some(b"2".to_vec())]
        ]
    );
    mysql_query(&mut mysql, "DROP SEQUENCE seq_native");
    mysql_query(&mut mysql, "DROP TABLE seq_mysql");
    mysql_query(&mut mysql, "DROP TABLE prep_mysql");
    mysql_query(&mut mysql, "DROP DATABASE public");
    mysql_packet(&mut mysql, 0, &[0x01]);
    mysql_packet(&mut observer, 0, &[0x01]);
    assert!(status.success(), "identity libpq differential failed");
    assert_eq!(middle, 2);
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["passed"], true);
    assert!(summary["paired_inputs"].as_u64().unwrap() >= 1100);
    assert_eq!(summary["scenarios"], 158);
    assert_eq!(summary["protocols"], 2);
    assert_eq!(summary["negative_checks"], 6);
    for field in ["reference_database", "pg_connections"] {
        assert_eq!(summary["cleanup"][field], true);
    }
    drop(child);
    drop(cleanup);
    assert!(TcpStream::connect(pg).is_err());
    assert!(TcpStream::connect(mysql_address).is_err());
}

#[test]
fn pg11_35() {
    use std::io::BufRead;
    use std::process::{Child, Stdio};
    struct ServerProcess(Option<Child>);
    impl ServerProcess {
        fn stop(&mut self) {
            if let Some(mut child) = self.0.take() {
                assert!(
                    Command::new("kill")
                        .args(["-TERM", &child.id().to_string()])
                        .status()
                        .unwrap()
                        .success()
                );
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        assert!(status.success(), "server normal shutdown: {status}");
                        break;
                    }
                    if std::time::Instant::now() > deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("server did not shut down normally");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    impl Drop for ServerProcess {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = Command::new("kill")
                    .args(["-TERM", &child.id().to_string()])
                    .status();
                for _ in 0..300 {
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let binary = std::env::var("PG11_SERVER_BINARY").expect("real server binary required");
    let pd = std::env::var("PG11_PD_ADDRESS").expect("isolated RealTiKV PD required");
    let target = std::env::var("PG11_TARGET_DSN").expect("PG11_TARGET_DSN required");
    let mysql_port: u16 = std::env::var("PG11_MYSQL_PORT")
        .expect("PG11_MYSQL_PORT required")
        .parse()
        .unwrap();
    let pg_port: u16 = std::env::var("PG11_PG_PORT").unwrap().parse().unwrap();
    let status_port: u16 = std::env::var("PG11_STATUS_PORT").unwrap().parse().unwrap();
    let database = format!("pg1135_{}", std::process::id());
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-35-evidence")
        .join(std::process::id().to_string());
    std::fs::create_dir_all(&evidence).unwrap();
    let start = |generation| {
        let log = std::fs::File::create(evidence.join(format!("server-{generation}.log"))).unwrap();
        let child = Command::new(&binary)
            .args([
                "--store=tikv".to_owned(),
                format!("--path={pd}"),
                "--host=127.0.0.1".to_owned(),
                format!("-P={mysql_port}"),
                format!("--postgres-port={pg_port}"),
                "--report-status=true".to_owned(),
                "--status-host=127.0.0.1".to_owned(),
                format!("--status={status_port}"),
                "--socket=".to_owned(),
            ])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut process = ServerProcess(Some(child));
        for _ in 0..600 {
            if TcpStream::connect(("127.0.0.1", pg_port)).is_ok() {
                return process;
            }
            assert!(
                process.0.as_mut().unwrap().try_wait().unwrap().is_none(),
                "real server exited before readiness; see {}",
                evidence.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("real server readiness timeout: {}", evidence.display());
    };
    let connect_native = || {
        let mut socket = TcpStream::connect(("127.0.0.1", mysql_port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        mysql_handshake(&mut socket);
        socket
    };
    let mut server = start(1);
    let mut mysql = connect_native();
    mysql_query(&mut mysql, &format!("CREATE DATABASE {database}"));
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE SEQUENCE seq_native START WITH 5 NOCACHE",
    );
    mysql_query(
        &mut mysql,
        "CREATE TABLE native_ids(id BIGINT AUTO_INCREMENT PRIMARY KEY,v INT)",
    );
    mysql_query(&mut mysql, "INSERT INTO native_ids(v) VALUES(1)");
    let auto = mysql_query(&mut mysql, "SELECT LAST_INSERT_ID()");
    assert_eq!(auto, vec![vec![Some(b"1".to_vec())]]);
    let first = mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)");
    let last = mysql_query(&mut mysql, "SELECT LASTVAL(seq_native)");
    assert_eq!(first, vec![vec![Some(b"5".to_vec())]]);
    assert_eq!(first, last);
    let mut fixture = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg11_35.py"))
        .args([pg_port.to_string(), database.clone()])
        .env("PG11_TARGET_DSN", format!("{target} dbname={database}"))
        .env("PG11_35_EVIDENCE_DIR", evidence.join("client"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut restarted = false;
    for line in std::io::BufReader::new(fixture.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line == "PG11_35_RESTART" {
            assert!(!restarted);
            assert_eq!(mysql_query(&mut mysql, "SELECT LASTVAL(seq_native)"), last);
            assert_eq!(mysql_query(&mut mysql, "SELECT LAST_INSERT_ID()"), auto);
            assert_eq!(
                mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)"),
                vec![vec![Some(b"6".to_vec())]]
            );
            mysql_query(&mut mysql, "INSERT INTO native_ids(v) VALUES(2)");
            assert_eq!(
                mysql_query(&mut mysql, "SELECT LAST_INSERT_ID()"),
                vec![vec![Some(b"2".to_vec())]]
            );
            std::fs::write(
                evidence.join("mysql.json"),
                serde_json::to_vec(&serde_json::json!({
                    "before_nextval":first, "before_lastval":last,"before_last_insert_id":auto,
                    "after_pg_nextval":6,"after_pg_last_insert_id":2
                }))
                .unwrap(),
            )
            .unwrap();
            mysql_packet(&mut mysql, 0, &[1]);
            drop(mysql);
            server.stop();
            assert!(TcpStream::connect(("127.0.0.1", pg_port)).is_err());
            server = start(2);
            mysql = connect_native();
            mysql_query(&mut mysql, &format!("USE {database}"));
            fixture
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"restarted\n")
                .unwrap();
            restarted = true;
        }
    }
    let status = fixture.wait().unwrap();
    mysql_query(&mut mysql, &format!("DROP DATABASE {database}"));
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    server.stop();
    assert!(status.success(), "real sequence fixture: {status}");
    assert!(restarted, "normal restart checkpoint was not reached");
    println!("PG11_35_EVIDENCE={}", evidence.display());
}

#[test]
fn pg11_36() {
    use std::io::BufRead;
    use std::process::{Child, Stdio};
    struct ServerProcess(Option<Child>);
    impl ServerProcess {
        fn stop(&mut self) {
            if let Some(mut child) = self.0.take() {
                assert!(
                    Command::new("kill")
                        .args(["-TERM", &child.id().to_string()])
                        .status()
                        .unwrap()
                        .success()
                );
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        assert!(status.success(), "server normal shutdown: {status}");
                        break;
                    }
                    if std::time::Instant::now() > deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("server did not shut down normally");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    impl Drop for ServerProcess {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = Command::new("kill")
                    .args(["-TERM", &child.id().to_string()])
                    .status();
                for _ in 0..300 {
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let binary = std::env::var("PG11_SERVER_BINARY").expect("real server binary required");
    let pd = std::env::var("PG11_PD_ADDRESS").expect("isolated RealTiKV PD required");
    let target = std::env::var("PG11_TARGET_DSN").expect("PG11_TARGET_DSN required");
    let mysql_port: u16 = std::env::var("PG11_MYSQL_PORT")
        .expect("PG11_MYSQL_PORT required")
        .parse()
        .unwrap();
    let pg_port: u16 = std::env::var("PG11_PG_PORT").unwrap().parse().unwrap();
    let status_port: u16 = std::env::var("PG11_STATUS_PORT").unwrap().parse().unwrap();
    let database = format!("pg1136_{}", std::process::id());
    let evidence = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/pg11-36-evidence")
        .join(std::process::id().to_string());
    std::fs::create_dir_all(&evidence).unwrap();
    let start = |generation| {
        let log = std::fs::File::create(evidence.join(format!("server-{generation}.log"))).unwrap();
        let child = Command::new(&binary)
            .args([
                "--store=tikv".to_owned(),
                format!("--path={pd}"),
                "--host=127.0.0.1".to_owned(),
                format!("-P={mysql_port}"),
                format!("--postgres-port={pg_port}"),
                "--report-status=true".to_owned(),
                "--status-host=127.0.0.1".to_owned(),
                format!("--status={status_port}"),
                "--socket=".to_owned(),
            ])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut process = ServerProcess(Some(child));
        for _ in 0..600 {
            if TcpStream::connect(("127.0.0.1", pg_port)).is_ok() {
                return process;
            }
            assert!(
                process.0.as_mut().unwrap().try_wait().unwrap().is_none(),
                "real server exited before readiness; see {}",
                evidence.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("real server readiness timeout: {}", evidence.display());
    };
    let connect_native = || {
        let mut socket = TcpStream::connect(("127.0.0.1", mysql_port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        mysql_handshake(&mut socket);
        socket
    };
    let mut server = start(1);
    let mut mysql = connect_native();
    mysql_query(&mut mysql, &format!("CREATE DATABASE {database}"));
    mysql_query(&mut mysql, &format!("USE {database}"));
    mysql_query(
        &mut mysql,
        "CREATE SEQUENCE seq_native START WITH 5 NOCACHE",
    );
    mysql_query(
        &mut mysql,
        "CREATE TABLE native_ids(id BIGINT AUTO_INCREMENT PRIMARY KEY,v INT)",
    );
    mysql_query(&mut mysql, "INSERT INTO native_ids(v) VALUES(1)");
    let auto = mysql_query(&mut mysql, "SELECT LAST_INSERT_ID()");
    assert_eq!(auto, vec![vec![Some(b"1".to_vec())]]);
    let first = mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)");
    let last = mysql_query(&mut mysql, "SELECT LASTVAL(seq_native)");
    assert_eq!(first, vec![vec![Some(b"5".to_vec())]]);
    assert_eq!(first, last);
    let mut fixture = Command::new("python3")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pg11_36.py"))
        .args([pg_port.to_string(), database.clone()])
        .env("PG11_TARGET_DSN", format!("{target} dbname={database}"))
        .env("PG11_36_EVIDENCE_DIR", evidence.join("client"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut restarted = false;
    let mut summary_seen = false;
    for line in std::io::BufReader::new(fixture.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        println!("{line}");
        if line.starts_with('{') {
            let o: serde_json::Value = serde_json::from_str(&line).unwrap();
            if o["summary"] == true {
                assert_eq!(o["scenarios"], 32);
                assert_eq!(o["negative_checks"], 6);
                summary_seen = true;
            }
        }
        if line == "PG11_36_RESTART" {
            assert!(!restarted);
            assert_eq!(mysql_query(&mut mysql, "SELECT LASTVAL(seq_native)"), last);
            assert_eq!(mysql_query(&mut mysql, "SELECT LAST_INSERT_ID()"), auto);
            assert_eq!(
                mysql_query(&mut mysql, "SELECT NEXTVAL(seq_native)"),
                vec![vec![Some(b"6".to_vec())]]
            );
            mysql_query(&mut mysql, "INSERT INTO native_ids(id,v) VALUES(900,2)");
            mysql_query(&mut mysql, "INSERT INTO native_ids(id,v) VALUES(NULL,3)");
            assert_eq!(
                mysql_query(&mut mysql, "SELECT LAST_INSERT_ID()"),
                vec![vec![Some(b"901".to_vec())]]
            );
            std::fs::write(
                evidence.join("mysql.json"),
                serde_json::to_vec(&serde_json::json!({
                    "before_nextval":first, "before_lastval":last,"before_last_insert_id":auto,
                    "after_pg_nextval":6,"after_pg_last_insert_id":901
                }))
                .unwrap(),
            )
            .unwrap();
            mysql_packet(&mut mysql, 0, &[1]);
            drop(mysql);
            server.stop();
            assert!(TcpStream::connect(("127.0.0.1", pg_port)).is_err());
            server = start(2);
            mysql = connect_native();
            mysql_query(&mut mysql, &format!("USE {database}"));
            fixture
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"restarted\n")
                .unwrap();
            restarted = true;
        }
    }
    let status = fixture.wait().unwrap();
    mysql_query(&mut mysql, &format!("DROP DATABASE {database}"));
    mysql_packet(&mut mysql, 0, &[1]);
    drop(mysql);
    server.stop();
    assert!(status.success(), "real identity fixture: {status}");
    assert!(summary_seen, "all identity scenarios must execute");
    assert!(restarted, "normal restart checkpoint was not reached");
    println!("PG11_36_EVIDENCE={}", evidence.display());
}

#[test]
fn pg13_001_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_001_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_002_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_policy_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-policy-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_002_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_003_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_ns_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-namespace-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_003_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_004_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_acl_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-namespace-acl-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_004_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_005_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_rel_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-relation-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_005_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_006_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_name_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-regclass-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_006_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_007_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_kind_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-kind-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_007_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_008_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_life_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-life-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_008_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_009_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_decl_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-decl-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_009_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_010_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_null_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-null-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_010_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_011_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_type_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-type-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_011_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_012_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_array_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-array-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_012_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_013_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain,
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_format_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-format-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_013_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_014_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_index_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='idx_contract' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-index-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_014_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    let handle = models.iter().find(|m| m.Name.O == "idx_handle");
    if output.status.success() {
        let handle = handle.expect("real handle model");
        assert!(handle.PKIsHandle && !handle.Indices.iter().any(|i| i.Primary));
    }
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    if output.status.success() {
        let observations = mysql_observations.borrow();
        let final_indexes = observations.last().unwrap();
        for name in ["PRIMARY", "idx_contract_ba_new", "idx_contract_uq"] {
            assert!(
                final_indexes
                    .iter()
                    .any(|row| row[0].as_deref() == Some(name.as_bytes())),
                "{final_indexes:?}"
            );
        }
    }
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_015_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_order_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='idx_contract' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-order-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_015_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_016_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_def_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='idx_contract' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-def-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_016_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_017_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_aux_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='idx_contract' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-aux-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_017_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_018_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_con_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='con_parent' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-constraint-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_018_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_019_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_fk_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='con_parent' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-fk-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_019_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_020_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_check_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='check_doc' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-check-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_020_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_021_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_state_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='state_doc' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-state-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_021_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_022_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_default_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT index_name FROM information_schema.statistics WHERE table_schema='{database}' AND table_name='def_doc' ORDER BY index_name,seq_in_index")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-default-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_022_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_023_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_default_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        mysql_observations.borrow_mut().push(mysql_query(socket, &format!("SELECT column_name,column_default FROM information_schema.columns WHERE table_schema='{database}' AND table_name='def_doc' ORDER BY ordinal_position")));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-deparse-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_023_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_024_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_gen_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_owner"), format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native.execute(&format!("CREATE TABLE {database}.native_control(x INT,y INT GENERATED ALWAYS AS(x+1) STORED,d INT DEFAULT 7)")).unwrap();
    let native_control = mysql_query(
        &mut mysql_socket,
        &format!(
            "SELECT column_name,column_default,generation_expression FROM information_schema.columns WHERE table_schema='{database}' AND table_name='native_control' ORDER BY ordinal_position"
        ),
    );
    let native_generated_default = native_control
        .iter()
        .find(|row| row[0].as_deref() == Some(b"y"))
        .unwrap()[1]
        .clone();
    native
        .execute(&format!("DROP TABLE {database}.native_control"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(vec![native_control]);
    let probe = |socket: &mut TcpStream| {
        assert_eq!(
            mysql_query(socket, &format!("SELECT id FROM {database}.health")),
            vec![vec![Some(b"13".to_vec())]]
        );
        let observed = mysql_query(
            socket,
            &format!(
                "SELECT column_name,column_default,generation_expression FROM information_schema.columns WHERE table_schema='{database}' AND table_name='def_doc' ORDER BY ordinal_position"
            ),
        );
        if let Some(generated) = observed.iter().find(|row| row[0].as_deref() == Some(b"y")) {
            assert_eq!(
                generated[1], native_generated_default,
                "native generated default projection must retain native semantics"
            );
            assert!(
                generated[2]
                    .as_ref()
                    .is_some_and(|expression| !expression.is_empty()),
                "native generation expression must remain visible"
            );
        }
        mysql_observations.borrow_mut().push(observed);
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-generated-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_owner"), format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_024_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_025_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_view_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_base(id INT,label TEXT)"
        ))
        .unwrap();
    native
        .execute(&format!(
            "INSERT INTO {database}.native_base VALUES(1,'native')"
        ))
        .unwrap();
    native.execute(&format!("CREATE VIEW {database}.view_native AS SELECT IFNULL(label,'x') AS label FROM {database}.native_base")).unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT label FROM {database}.view_native"));
        assert_eq!(native_view, vec![vec![Some(b"native".to_vec())]]);
        mysql_observations.borrow_mut().push((health, native_view));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-view-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_025_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_026_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_refresh_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_base(id INT,label TEXT)"
        ))
        .unwrap();
    native
        .execute(&format!(
            "INSERT INTO {database}.native_base VALUES(1,'native')"
        ))
        .unwrap();
    native.execute(&format!("CREATE VIEW {database}.view_native AS SELECT IFNULL(label,'x') AS label FROM {database}.native_base")).unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT label FROM {database}.view_native"));
        assert_eq!(native_view, vec![vec![Some(b"native".to_vec())]]);
        mysql_observations.borrow_mut().push((health, native_view));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-refresh-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_026_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_027_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_sequence_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        mysql_observations.borrow_mut().push((health, native_view));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-sequence-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_027_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_028_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_sequence_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        mysql_observations.borrow_mut().push((health, native_view));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-sequence-owned-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_028_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_029_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_identity_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        mysql_observations.borrow_mut().push((health, native_view));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-identity-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_029_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_030_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_schemata_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    for suffix in ["group", "member"] {
        native
            .execute(&format!("CREATE ROLE {database}_{suffix}"))
            .unwrap();
    }
    native
        .execute(&format!("GRANT {database}_group TO {database}_member"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_member TO '{database}_reader'@'%' "
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_schemata = mysql_query(
            socket,
            &format!(
                "SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{database}'"
            ),
        );
        assert_eq!(
            native_schemata,
            vec![vec![Some(database.as_bytes().to_vec())]]
        );
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_schemata));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-schemata-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        for suffix in ["member", "group"] {
            cleaned &= native
                .execute(&format!("DROP ROLE IF EXISTS {database}_{suffix}"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_030_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_031_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_tables_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    for suffix in ["group", "member"] {
        native
            .execute(&format!("CREATE ROLE {database}_{suffix}"))
            .unwrap();
    }
    native
        .execute(&format!("GRANT {database}_group TO {database}_member"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_member TO '{database}_reader'@'%' "
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_tables = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_auto'"
            ),
        );
        assert_eq!(native_tables, vec![vec![Some(b"native_auto".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_tables, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-tables-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        for suffix in ["member", "group"] {
            cleaned &= native
                .execute(&format!("DROP ROLE IF EXISTS {database}_{suffix}"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_031_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_032_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_views_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    for suffix in ["group", "member"] {
        native
            .execute(&format!("CREATE ROLE {database}_{suffix}"))
            .unwrap();
    }
    native
        .execute(&format!("GRANT {database}_group TO {database}_member"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_member TO '{database}_reader'@'%' "
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_auto'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_auto".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-views-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        for suffix in ["member", "group"] {
            cleaned &= native
                .execute(&format!("DROP ROLE IF EXISTS {database}_{suffix}"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_032_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_033_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_columns_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    for suffix in ["group", "member"] {
        native
            .execute(&format!("CREATE ROLE {database}_{suffix}"))
            .unwrap();
    }
    native
        .execute(&format!("GRANT {database}_group TO {database}_member"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_member TO '{database}_reader'@'%' "
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_auto'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_auto".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-columns-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        for suffix in ["member", "group"] {
            cleaned &= native
                .execute(&format!("DROP ROLE IF EXISTS {database}_{suffix}"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_033_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_034_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_sizes_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_auto'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_auto".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-sizes-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_034_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_035_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_defaults_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_auto'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_auto".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-defaults-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_035_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_036_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_id_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_auto(id BIGINT PRIMARY KEY AUTO_INCREMENT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.native_auto(v) VALUES(1)"))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_auto"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_auto'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_auto".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-identity-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_036_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_037_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_tc_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE ROLE {database}_owner"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_owner TO '{database}_reader'@'%'"
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_plain(id BIGINT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!(
            "INSERT INTO {database}.native_plain(id,v) VALUES(1,1)"
        ))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_plain"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_plain'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_plain".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-table-constraints-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        cleaned &= native
            .execute(&format!("DROP ROLE IF EXISTS {database}_owner"))
            .is_ok();
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_037_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_038_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_kcu_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE ROLE {database}_owner"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_owner TO '{database}_reader'@'%'"
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_plain(id BIGINT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!(
            "INSERT INTO {database}.native_plain(id,v) VALUES(1,1)"
        ))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_plain"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_plain'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_plain".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-key-column-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        cleaned &= native
            .execute(&format!("DROP ROLE IF EXISTS {database}_owner"))
            .is_ok();
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_038_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_039_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_rc_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE ROLE {database}_owner"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_owner TO '{database}_reader'@'%'"
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_plain(id BIGINT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!(
            "INSERT INTO {database}.native_plain(id,v) VALUES(1,1)"
        ))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_plain"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_plain'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_plain".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-referential-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        cleaned &= native
            .execute(&format!("DROP ROLE IF EXISTS {database}_owner"))
            .is_ok();
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_039_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pg13_040_differential() {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN required (no skip)"
    );
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server_with_auth(
        domain.clone(),
        Some(0),
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    let _close = CloseServer(&server);
    let address = server.postgres_listener_addr().unwrap();
    let mysql = server.listener_addr().unwrap();
    let database = format!("pg13_ccu_{}_{}", std::process::id(), address.port());
    native
        .execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    for role in [format!("{database}_reader")] {
        native
            .execute(&format!(
                "CREATE USER '{role}'@'%' IDENTIFIED WITH mysql_native_password BY ''"
            ))
            .unwrap();
    }
    native
        .execute(&format!("CREATE ROLE {database}_owner"))
        .unwrap();
    native
        .execute(&format!(
            "GRANT {database}_owner TO '{database}_reader'@'%'"
        ))
        .unwrap();
    native
        .execute(&format!("CREATE TABLE {database}.health (id INT)"))
        .unwrap();
    native
        .execute(&format!("INSERT INTO {database}.health VALUES (13)"))
        .unwrap();
    let mut mysql_socket = TcpStream::connect(mysql).unwrap();
    mysql_socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    mysql_handshake(&mut mysql_socket);
    native
        .execute(&format!(
            "CREATE TABLE {database}.native_plain(id BIGINT, v INT)"
        ))
        .unwrap();
    native
        .execute(&format!(
            "INSERT INTO {database}.native_plain(id,v) VALUES(1,1)"
        ))
        .unwrap();
    let mysql_observations = std::cell::RefCell::new(Vec::new());
    let probe = |socket: &mut TcpStream| {
        let health = mysql_query(socket, &format!("SELECT id FROM {database}.health"));
        assert_eq!(health, vec![vec![Some(b"13".to_vec())]]);
        let native_view = mysql_query(socket, &format!("SELECT id,v FROM {database}.native_plain"));
        assert_eq!(
            native_view,
            vec![vec![Some(b"1".to_vec()), Some(b"1".to_vec())]]
        );
        let native_views = mysql_query(
            socket,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{database}' AND TABLE_NAME='native_plain'"
            ),
        );
        assert_eq!(native_views, vec![vec![Some(b"native_plain".to_vec())]]);
        let models = domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
            .unwrap();
        let model_ids: Vec<_> = models
            .iter()
            .filter_map(|t| t.model_meta.as_ref())
            .map(|m| {
                (
                    m.ID,
                    m.Name.O.clone(),
                    m.PostgreSQLNamespace.clone(),
                    m.PostgreSQLOwner,
                )
            })
            .collect();
        mysql_observations
            .borrow_mut()
            .push((health, native_view, native_views, model_ids));
    };
    probe(&mut mysql_socket);
    let evidence = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "pg13-column-usage-evidence-{}-{}",
            std::process::id(),
            address.port()
        ));
    std::fs::create_dir_all(&evidence).unwrap();
    let build = serde_json::json!({
        "head": String::from_utf8(Command::new("git").args(["rev-parse","HEAD"]).output().unwrap().stdout).unwrap().trim(),
        "binary": std::env::current_exe().unwrap(), "cargo_target_dir": std::env::var("CARGO_TARGET_DIR").unwrap(),
        "profile": "default features", "storage": "CreateAnalyzeSession test storage",
        "authentication": "BootstrapRootAndNativeAccounts; native empty-password fixture accounts verified, not SET ROLE"
    });
    std::fs::write(evidence.join("rust-build.json"), build.to_string()).unwrap();
    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let cleanup = Cleanup(|| {
        server.close();
        let mut cleaned = native
            .execute(&format!("DROP DATABASE IF EXISTS {database}"))
            .is_ok();
        for role in [format!("{database}_reader")] {
            cleaned &= native
                .execute(&format!("DROP USER IF EXISTS '{role}'@'%'"))
                .is_ok();
        }
        cleaned &= native
            .execute(&format!("DROP ROLE IF EXISTS {database}_owner"))
            .is_ok();
        let record = serde_json::json!({"objects_cleaned":cleaned,"postgres_closed":TcpStream::connect(address).is_err(),"mysql_closed":TcpStream::connect(mysql).is_err()});
        std::fs::write(evidence.join("rust-cleanup.json"), record.to_string()).unwrap();
        assert!(cleaned, "native fixture cleanup failed");
    });
    let child = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg13_040_libpq.py"
        ))
        .arg(address.port().to_string())
        .arg(&database)
        .env("PG13_EVIDENCE_DIR", &evidence)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                // Allow the independent client to run its reference-side finally block.
                let _ = Command::new("kill")
                    .args(["-TERM", &c.id().to_string()])
                    .status();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while c.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child = ChildGuard(Some(child.expect("Python 3 required")));
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        probe(&mut mysql_socket);
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    probe(&mut mysql_socket);
    let models = domain
        .info_schema()
        .SchemaTableInfos(&astersql_infoschema::CiString::new(&database))
        .unwrap();
    let models: Vec<_> = models
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .collect();
    std::fs::write(
        evidence.join("shared-models.json"),
        serde_json::to_vec_pretty(&models).unwrap(),
    )
    .unwrap();
    std::fs::write(
        evidence.join("mysql-observations.json"),
        serde_json::to_vec_pretty(&*mysql_observations.borrow()).unwrap(),
    )
    .unwrap();
    drop(mysql_socket);
    drop(cleanup);
    assert!(TcpStream::connect(address).is_err());
    assert!(TcpStream::connect(mysql).is_err());
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!(
        "evidence={} mysql health before/during/after and listeners cleaned",
        evidence.display()
    );
    assert!(
        output.status.success(),
        "libpq database differential failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
