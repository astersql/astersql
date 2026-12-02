// Copyright 2026 AsterSQL.

/// Repeatedly bootstrapping and closing the canonical Domain must not retain an
/// unbounded amount of allocator-owned heap. This is the Rust counterpart of
/// Go's `TestMemoryLeak`: `CreateAnalyzeSession` creates the real in-memory
/// mock KV store and bootstraps the production session/Domain stack.
#[test]
fn test_memory_leak() {
    use std::sync::mpsc;

    const MIB: u64 = 1024 * 1024;
    const CYCLES: usize = 20;

    let old_heap_in_use = astersql_util_memory::memstats::ForceReadMemStats().heap_inuse;

    // Every cycle still owns an independent real mock store and canonical
    // Domain, matching Go's initAndCloseTiDB workload.  They do not share
    // mutable state, so execute them concurrently and use the channel only as
    // an explicit resource-termination acknowledgement before measuring heap.
    let (closed_tx, closed_rx) = mpsc::channel();
    let mut workers = Vec::with_capacity(CYCLES);
    for _ in 0..CYCLES {
        let closed_tx = closed_tx.clone();
        workers.push(std::thread::spawn(move || {
            let (domain, session) = astersql_session::runtime::CreateAnalyzeSession()
                .expect("create mock store and bootstrap session");
            drop(session);
            domain.close();
            drop(domain);
            closed_tx.send(()).expect("report closed Domain");
        }));
    }
    drop(closed_tx);
    assert_eq!(closed_rx.iter().count(), CYCLES);
    for worker in workers {
        worker.join().expect("bootstrap/close worker");
    }

    let heap_in_use = astersql_util_memory::memstats::ForceReadMemStats().heap_inuse;
    let growth = heap_in_use.saturating_sub(old_heap_in_use);
    let limit = if astersql_util_syncutil::EnableDeadlock {
        5_400 * MIB
    } else {
        900 * MIB
    };
    assert!(
        growth < limit,
        "{CYCLES} bootstrap/close cycles retained {growth} bytes of heap (limit {limit})"
    );
}

// server 库级 canonical 单测：重复创建/关闭监听器。
//
// 验证多次 `new` → `init_tidb_listener` → `close` 循环不会泄漏监听地址，
// 每次 close 后 `listener_addr` 应为空。

/// 连续四次创建并关闭 Server，监听器地址应在 close 后清空。
#[test]
fn canonical_server_library_repeated_create_close_releases_listeners() {
    use crate::server::{Server, ServerConfig, ServerDriver};
    use std::sync::Arc;

    /// 测试用最小 ServerDriver。
    struct Driver;
    impl ServerDriver for Driver {
        fn name(&self) -> &str {
            "canonical"
        }
    }

    for _ in 0..4 {
        let mut config = ServerConfig::default();
        config.host = "127.0.0.1".into();
        // 临时端口，避免与并行测试抢占固定端口。
        config.port = 0;
        config.status.report_status = false;
        let server = Server::new(config, Arc::new(Driver)).unwrap();
        server.init_tidb_listener().unwrap();
        assert!(server.listener_addr().is_some());
        server.close();
        assert!(server.listener_addr().is_none());
    }
}

#[cfg(unix)]
#[test]
fn canonical_server_binds_and_removes_configured_unix_socket() {
    use crate::server::{Server, ServerConfig, ServerDriver};
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    struct Driver;
    impl ServerDriver for Driver {
        fn name(&self) -> &str {
            "canonical"
        }
    }

    let socket = std::path::PathBuf::from(format!(
        "/tmp/astersql-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut config = ServerConfig::default();
    config.host = "127.0.0.1".into();
    config.port = 0;
    config.socket = Some(socket.to_string_lossy().into_owned());
    config.status.report_status = false;

    let server = Server::new(config, Arc::new(Driver)).unwrap();
    server.init_tidb_listener().unwrap();
    assert!(std::fs::metadata(&socket).unwrap().file_type().is_socket());
    let client = UnixStream::connect(&socket).unwrap();
    drop(client);

    server.close();
    assert!(!socket.exists());
}

#[test]
fn proxy_protocol_v1_v2_and_fallback_preserve_source_address() {
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    fn exchange(payload: Vec<u8>, fallbackable: bool) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.write_all(&payload).unwrap();
        });
        let (mut stream, peer) = listener.accept().unwrap();
        let source = crate::server::proxy_source_addr(
            &mut stream,
            peer,
            "127.0.0.0/8",
            fallbackable,
            Duration::from_secs(1),
        )
        .unwrap()
        .unwrap();
        client.join().unwrap();
        source
    }

    assert_eq!(
        exchange(
            b"PROXY TCP4 192.0.2.10 127.0.0.1 4567 4000\r\n".to_vec(),
            false,
        ),
        "192.0.2.10:4567".parse().unwrap()
    );
    let mut v2 = b"\r\n\r\n\0\r\nQUIT\n\x21\x11\0\x0c".to_vec();
    v2.extend_from_slice(&[198, 51, 100, 8, 127, 0, 0, 1, 0x17, 0x70, 0x0f, 0xa0]);
    assert_eq!(exchange(v2, false), "198.51.100.8:6000".parse().unwrap());
    assert!(exchange(b"mysql".to_vec(), true).ip().is_loopback());
}

#[test]
fn TestProxyProtocolWithIpFallbackable() {
    use crate::mysql_compat_test_support::{
        MysqlCompatServer, MysqlTestClient, TextValue, WireResponse,
    };
    use std::io::Write;
    use std::net::TcpStream;

    fn own_host(client: &mut MysqlTestClient, other_connection: Option<u32>) -> Vec<u8> {
        let connection_id =
            TextValue::Bytes(client.handshake.connection_id.to_string().into_bytes());
        let response = client
            .query("SHOW PROCESSLIST")
            .expect("query live process list");
        let WireResponse::ResultSet(result) = response else {
            panic!("expected a process list result set: {response:?}");
        };
        if let Some(other_connection) = other_connection {
            let other_id = TextValue::Bytes(other_connection.to_string().into_bytes());
            assert!(
                result.rows.iter().any(|row| row.first() == Some(&other_id)),
                "the proxied session must still appear in the direct session's process list"
            );
        }
        // Select this client's row by connection ID before inspecting Host.
        let matching_rows: Vec<_> = result
            .rows
            .iter()
            .filter(|row| row.first() == Some(&connection_id))
            .collect();
        let [row] = matching_rows.as_slice() else {
            panic!(
                "expected one process row for {connection_id:?}: {:?}",
                result.rows
            );
        };
        let Some(TextValue::Bytes(host)) = row.get(2) else {
            panic!("expected a HOST value in the process row: {row:?}");
        };
        host.clone()
    }

    let server = MysqlCompatServer::start_with_config(|config| {
        config.status.report_status = false;
        config.proxy_protocol_enabled = true;
        config.proxy_protocol_networks = "*".into();
        config.proxy_protocol_fallbackable = true;
    })
    .expect("start MySQL listener with PROXY protocol fallback enabled");

    let addr = server.mysql_addr();
    let mut stream = TcpStream::connect(addr).expect("connect with PROXY header");
    let mut header = b"\r\n\r\n\0\r\nQUIT\n\x21\x11\0\x0c".to_vec();
    header.extend_from_slice(&[192, 168, 1, 2, 127, 0, 0, 1]);
    header.extend_from_slice(&60055_u16.to_be_bytes());
    header.extend_from_slice(&addr.port().to_be_bytes());
    stream
        .write_all(&header)
        .expect("send PROXY v2 TCP4 header");
    let mut proxied = MysqlTestClient::connect_stream(stream, "root", 0, None, &[])
        .expect("authenticate proxied session");
    assert_eq!(own_host(&mut proxied, None), b"192.168.1.2:60055");

    // Keep the proxied session visible while checking the direct connection.
    let mut direct = server
        .connect_root(0, None)
        .expect("authenticate direct session");
    assert_ne!(
        proxied.handshake.connection_id,
        direct.handshake.connection_id
    );
    let host = own_host(&mut direct, Some(proxied.handshake.connection_id));
    assert!(
        host.starts_with(b"127.0.0.1:"),
        "unexpected direct HOST: {host:?}"
    );
}

#[test]
fn invalid_proxy_network_is_rejected_before_listening() {
    use crate::server::{Server, ServerConfig, ServerDriver};
    use std::sync::Arc;

    struct Driver;
    impl ServerDriver for Driver {
        fn name(&self) -> &str {
            "canonical"
        }
    }
    let mut config = ServerConfig::default();
    config.proxy_protocol_networks = "127.0.0.1/99".into();
    let error = match Server::new(config, Arc::new(Driver)) {
        Ok(_) => panic!("invalid PROXY network must be rejected"),
        Err(error) => error,
    };
    assert!(error.contains("invalid PROXY"));
}

#[test]
fn tcp_packet_io_performs_real_rustls_handshake() {
    use crate::conn::PacketIo;
    use crate::runtime::TcpPacketIo;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConnection, StreamOwned};
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::thread;

    let fixtures = std::env::temp_dir().join(format!(
        "astersql-server-runtime-tls-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&fixtures).unwrap();
    let certificate = fixtures.join("server-cert.pem");
    let key = fixtures.join("server-key.pem");
    astersql_util::misc::CreateCertificates(
        &certificate,
        &key,
        2048,
        astersql_util::misc::PublicKeyAlgorithm::Rsa,
        astersql_util::misc::SignatureAlgorithm::Unspecified,
    )
    .unwrap();
    let path = |path: &Path| path.to_str().unwrap().to_owned();
    let server_config =
        astersql_util::security::NewTLSConfig(vec![astersql_util::security::WithCertAndKeyPath(
            path(&certificate),
            path(&key),
        )])
        .unwrap()
        .unwrap()
        .server_config()
        .unwrap();
    let client_config =
        astersql_util::security::NewTLSConfig(vec![astersql_util::security::WithCAPath(path(
            &certificate,
        ))])
        .unwrap()
        .unwrap()
        .client_config()
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut packet =
            TcpPacketIo::new_with_options(stream, 64 << 20, Some(server_config), None, None)
                .unwrap();
        packet.upgrade_to_tls().unwrap()
    });
    let stream = TcpStream::connect(address).unwrap();
    let connection = ClientConnection::new(
        Arc::clone(&client_config),
        ServerName::try_from("localhost").unwrap().to_owned(),
    )
    .unwrap();
    let mut stream = StreamOwned::new(connection, stream);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).unwrap();
    }
    let state = server.join().unwrap();
    assert!(matches!(state.version, 0x0303 | 0x0304));
    assert_ne!(state.cipher_suite, 0);
    std::fs::remove_dir_all(fixtures).unwrap();
}
