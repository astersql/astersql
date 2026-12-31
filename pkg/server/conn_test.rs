// Copyright 2026 AsterSQL.
// Copyright 2016 PingCAP, Inc.
// Licensed under the Apache License, Version 2.0.

// 客户端连接（conn）模块单元测试。
//
// 覆盖 MySQL 线协议命令字节、文本协议取值编码、取消令牌单调性，
// 以及认证插件名称与 TiDB 约定的一致性。

use super::conn::*;
use crate::server::ManagedConnection;

/// 校验 Command 与 MySQL 协议命令字节的映射；未知字节返回 UnsupportedCommand。
#[test]
fn command_bytes_follow_the_mysql_wire_protocol() {
    assert_eq!(Command::try_from(0x03).unwrap(), Command::Query);
    assert_eq!(Command::try_from(0x16).unwrap(), Command::StmtPrepare);
    assert_eq!(Command::try_from(0x1f).unwrap(), Command::ResetConnection);
    assert!(matches!(
        Command::try_from(0xff),
        Err(ConnError::UnsupportedCommand(0xff))
    ));
}

#[test]
fn command_duration_labels_only_multi_statement_queries_as_multi_stmt() {
    assert_eq!(
        command_sql_type(Command::Query, true, "Select"),
        "MultiStmt"
    );
    assert_eq!(command_sql_type(Command::Query, false, "Select"), "Select");
    assert_eq!(command_sql_type(Command::Ping, true, ""), "general");
}

/// 校验 Value 按 MySQL 文本协议编码：NULL 为 None，其余为字节串。
#[test]
fn values_have_mysql_text_protocol_encodings() {
    assert_eq!(Value::Null.encode_text(), None);
    assert_eq!(
        Value::Text("tidb".into()).encode_text(),
        Some(b"tidb".to_vec())
    );
    assert_eq!(Value::Signed(-42).encode_text(), Some(b"-42".to_vec()));
    assert_eq!(Value::Unsigned(42).encode_text(), Some(b"42".to_vec()));
    assert_eq!(Value::Float(1.25).encode_text(), Some(b"1.25".to_vec()));
}

/// 取消令牌一旦 cancel 后保持已取消状态（单调、不可逆）。
#[test]
fn cancellation_is_monotonic() {
    let token = CancellationToken::new();
    assert!(!token.is_cancelled());
    token.cancel();
    assert!(token.is_cancelled());
}

#[test]
fn connection_alive_is_installed_for_interruptible_statements() {
    for sql in [
        "select 1",
        "update t set a = 1",
        "begin",
        "set @a = 1",
        "explain select 1",
        "explain analyze select 1",
        "trace select 1",
    ] {
        assert!(
            should_install_connection_alive(sql),
            "expected a connection probe for {sql}"
        );
    }

    for sql in [
        "commit",
        "rollback",
        "create table t (a int)",
        "analyze table t",
        "load data infile '/tmp/a' into table t",
        "import into t from '/tmp/a.csv'",
        "backup database * to 'local:///tmp/backup'",
        "restore database * from 'local:///tmp/backup'",
    ] {
        assert!(
            !should_install_connection_alive(sql),
            "did not expect a connection probe for {sql}"
        );
    }
}

#[test]
fn tcp_connection_probe_observes_peer_disconnect() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    let packet = crate::runtime::TcpPacketIo::new(server, 1024).unwrap();
    let probe = packet.connection_alive_probe().unwrap();
    assert!(probe());

    drop(peer);
    assert!((0..100).any(|_| {
        if probe() {
            std::thread::sleep(std::time::Duration::from_millis(1));
            false
        } else {
            true
        }
    }));
}

/// 认证插件常量字符串须与 TiDB / MySQL 握手约定一致。
#[test]
fn authentication_plugin_names_match_tidb_contract() {
    assert_eq!(AUTH_NATIVE_PASSWORD, "mysql_native_password");
    assert_eq!(AUTH_CACHING_SHA2_PASSWORD, "caching_sha2_password");
    assert_eq!(AUTH_SOCKET, "auth_socket");
    assert_eq!(AUTH_CLEAR_PASSWORD, "mysql_clear_password");
}

#[test]
fn client_conn_implements_the_canonical_managed_connection_contract() {
    fn assert_managed<T: ManagedConnection>() {}
    assert_managed::<ClientConn>();
}

fn handshake_response_packet(capability: u32, attrs: &[u8], declared_len: u64) -> Vec<u8> {
    let mut packet = Vec::with_capacity(40 + attrs.len());
    packet.extend_from_slice(&capability.to_le_bytes());
    packet.extend_from_slice(&0_u32.to_le_bytes());
    packet.push(0);
    packet.extend_from_slice(&[0; 23]);
    packet.extend_from_slice(b"root\0\0");
    if capability & CLIENT_CONNECT_ATTRS != 0 {
        put_lenenc_int(&mut packet, declared_len);
        packet.extend_from_slice(attrs);
    }
    packet
}

#[test]
fn handshake_response_preserves_legacy_clients_and_rejects_truncated_attributes() {
    let legacy = handshake_response_packet(CLIENT_PROTOCOL_41, &[], 0);
    let response = parse_handshake_response(&legacy).unwrap();
    assert_eq!(response.user, "root");
    assert!(response.attrs.is_empty());

    let truncated = handshake_response_packet(
        CLIENT_PROTOCOL_41 | CLIENT_CONNECT_ATTRS,
        &[2, b'a', b'b', 2, b'c', b'd'],
        9,
    );
    assert!(matches!(
        parse_handshake_response(&truncated),
        Err(ConnError::MalformedPacket("connection attributes overflow"))
    ));
}

#[test]
fn handshake_response_rejects_attributes_over_the_one_mib_hard_limit() {
    let attrs = vec![0_u8; (1 << 20) + 1];
    let packet = handshake_response_packet(
        CLIENT_PROTOCOL_41 | CLIENT_CONNECT_ATTRS,
        &attrs,
        attrs.len() as u64,
    );

    assert!(matches!(
        parse_handshake_response(&packet),
        Err(ConnError::Session(message))
            if message == "connection refused: session connection attributes exceed the 1 MiB hard limit"
    ));
}

#[test]
fn go_merge_139_cursor_consumer_only_synchronizes_response_bytes() {
    use astersql_server_internal_resultset::{
        AttachCursorRUV2Tracker, New, NewCursorRUV2Tracker, ReportCursorRUV2Delta,
    };
    use astersql_util_execdetails::ruv2_metrics::{RUV2Metrics, kvrpcpb, tikvutil};
    use std::sync::Arc;
    let metrics = Arc::new(RUV2Metrics::default());
    let details = Arc::new(tikvutil::RUDetails::default());
    assert!(NewCursorRUV2Tracker(None, Some(details.clone())).is_none());
    assert!(NewCursorRUV2Tracker(Some(metrics.clone()), None).is_none());
    let mut raw = kvrpcpb::Ruv2::new();
    raw.set_coprocessor_response_bytes(3);
    details.AddRUV2(&raw);
    let tracker = NewCursorRUV2Tracker(Some(metrics.clone()), Some(details.clone())).unwrap();
    assert_eq!(metrics.TiKVCoprocessorResponseBytes(), 3);
    let source = astersql_util_sqlexec::SimpleRecordSet::new(Vec::new(), Vec::new(), 32);
    let mut result = New(Box::new(source), None);
    AttachCursorRUV2Tracker(result.as_mut(), Some(tracker));
    for (delta, expected) in [(6, 9), (4, 13), (0, 13)] {
        raw.set_coprocessor_response_bytes(delta);
        details.AddRUV2(&raw);
        ReportCursorRUV2Delta(result.as_mut());
        ReportCursorRUV2Delta(result.as_mut());
        assert_eq!(metrics.TiKVCoprocessorResponseBytes(), expected);
    }
    metrics.SetBypass(true);
    assert!(NewCursorRUV2Tracker(Some(metrics.clone()), Some(details.clone())).is_none());
    raw.set_coprocessor_response_bytes(7);
    details.AddRUV2(&raw);
    ReportCursorRUV2Delta(result.as_mut());
    assert_eq!(metrics.TiKVCoprocessorResponseBytes(), 13);
    metrics.SetBypass(false);
    ReportCursorRUV2Delta(result.as_mut());
    assert_eq!(metrics.TiKVCoprocessorResponseBytes(), 20);
    result.Close();
}

fn change_user_connection() -> (std::sync::Arc<ClientConn>, std::net::TcpStream) {
    change_user_connection_with_packet_limit(64 << 20)
}

fn change_user_connection_with_packet_limit(
    max_packet: u64,
) -> (std::sync::Arc<ClientConn>, std::net::TcpStream) {
    use std::io::{Read, Write};
    use std::sync::Arc;
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    domain.set_global_system_variable("max_allowed_packet", &max_packet.to_string());
    let driver = Arc::new(crate::runtime::ConcreteSessionDriver::new_for_test(
        domain.clone(),
        crate::runtime::BootstrapAuthMode::InsecureRootOnly,
    ));
    let server = crate::server::Server::new_test(
        crate::server::ServerConfig::default(),
        Arc::new(crate::runtime::CanonicalServerDriver),
    );
    server
        .set_connection_runtime(
            driver,
            Arc::new(crate::runtime::CanonicalConnectionDomain::new(domain)),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (socket, _) = listener.accept().unwrap();
    let connection = newClientConn(
        server,
        Box::new(crate::runtime::TcpPacketIo::new(socket, 32 << 20).unwrap()),
        vec![7; 20],
        false,
    );
    let handshake = std::thread::spawn(move || {
        let mut header = [0; 4];
        peer.read_exact(&mut header).unwrap();
        let size =
            usize::from(header[0]) | (usize::from(header[1]) << 8) | (usize::from(header[2]) << 16);
        peer.read_exact(&mut vec![0; size]).unwrap();
        let capability = (1_u32 << 9) | (1 << 15) | (1 << 19);
        let mut response = capability.to_le_bytes().to_vec();
        response.extend_from_slice(&(64_u32 << 20).to_le_bytes());
        response.push(45);
        response.extend_from_slice(&[0; 23]);
        response.extend_from_slice(b"root\0\0mysql_native_password\0");
        peer.write_all(&[response.len() as u8, 0, 0, 1]).unwrap();
        peer.write_all(&response).unwrap();
        peer
    });
    connection.handshake().unwrap();
    let peer = handshake.join().unwrap();
    let old = connection.getCtx().unwrap().unwrap();
    let cancel = CancellationToken::new();
    old.execute_query("CREATE DATABASE old_db", false, &cancel)
        .unwrap();
    connection.useDB("old_db", &cancel).unwrap();
    old.execute_query("CREATE TABLE preserved (id INT)", false, &cancel)
        .unwrap();
    old.execute_query("INSERT INTO preserved VALUES (37)", false, &cancel)
        .unwrap();
    (connection, peer)
}

#[derive(Clone)]
struct ChangeUserAuthAccount {
    plugin: String,
    password: Vec<u8>,
    socket_mapping: String,
}

struct ChangeUserAuthFixture {
    accounts: std::collections::HashMap<String, ChangeUserAuthAccount>,
    socket_os_user: String,
    requests: std::sync::Mutex<Vec<AuthRequest>>,
}

impl ChangeUserAuthFixture {
    fn account(&self, user: &str, host: &str) -> ConnResult<&ChangeUserAuthAccount> {
        self.accounts
            .get(user)
            .ok_or_else(|| ConnError::AccessDenied {
                user: user.into(),
                host: host.into(),
            })
    }
}

struct ChangeUserAuthSession {
    fixture: std::sync::Arc<ChangeUserAuthFixture>,
}

impl TiDBContext for ChangeUserAuthSession {
    fn state(&self) -> SessionState {
        SessionState {
            status: 0x0002,
            resource_group: "default".into(),
            ..SessionState::default()
        }
    }

    fn set_connection_status(&self, _: i32) {}

    fn wait_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(28_800)
    }

    fn in_transaction(&self) -> bool {
        false
    }

    fn auth_plugin_for_user(&self, user: &str, host: &str) -> ConnResult<String> {
        Ok(self.fixture.account(user, host)?.plugin.clone())
    }

    fn authenticate(&self, request: &AuthRequest) -> ConnResult<()> {
        self.fixture.requests.lock().unwrap().push(request.clone());
        let account = self
            .fixture
            .account(&request.identity.username, &request.identity.hostname)?;
        let accepted = if request.identity.plugin != account.plugin {
            false
        } else if account.plugin == AUTH_SOCKET {
            self.fixture.socket_os_user == request.identity.username
                || (!account.socket_mapping.is_empty()
                    && self.fixture.socket_os_user == account.socket_mapping)
        } else {
            request.auth_data == account.password
        };
        if accepted {
            Ok(())
        } else {
            Err(ConnError::AccessDenied {
                user: request.identity.username.clone(),
                host: request.identity.hostname.clone(),
            })
        }
    }

    fn set_compression(&self, _: CompressionAlgorithm, _: i32) {}

    fn set_process_info(&self, _: &str, _: u8) {}

    fn clear_process_info(&self) {}

    fn is_connection_admin(&self) -> bool {
        true
    }

    fn execute_init_connect(&self, _: &str) -> ConnResult<()> {
        Ok(())
    }

    fn use_db(&self, _: &str, _: &CancellationToken) -> ConnResult<()> {
        Ok(())
    }

    fn execute_query(
        &self,
        _: &str,
        _: bool,
        _: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        Ok(Vec::new())
    }

    fn field_list(&self, _: &str, _: &str) -> ConnResult<Vec<ColumnInfo>> {
        Ok(Vec::new())
    }

    fn prepare_statement(&self, _: &str, _: &CancellationToken) -> ConnResult<PreparedMetadata> {
        Err(ConnError::UnsupportedCommand(Command::StmtPrepare as u8))
    }

    fn execute_prepared_statement(
        &self,
        _: u32,
        _: &[crate::conn_stmt::BinaryParam],
        _: &CancellationToken,
    ) -> ConnResult<QueryResult> {
        Err(ConnError::UnsupportedCommand(Command::StmtExecute as u8))
    }

    fn close_prepared_statement(&self, _: u32) -> ConnResult<()> {
        Ok(())
    }

    fn execute_command(
        &self,
        _: Command,
        _: &[u8],
        _: &CancellationToken,
    ) -> ConnResult<Option<QueryResult>> {
        Ok(None)
    }

    fn change_user(&self, _: &[u8], _: &CancellationToken) -> ConnResult<()> {
        Ok(())
    }

    fn reset_connection(&self, _: &CancellationToken) -> ConnResult<()> {
        Ok(())
    }

    fn cancel(&self) {}

    fn close(&self) -> ConnResult<()> {
        Ok(())
    }

    fn last_statement(&self) -> String {
        String::new()
    }

    fn process_snapshot(&self) -> SessionProcessSnapshot {
        SessionProcessSnapshot {
            sql: String::new(),
            command: Command::Sleep as u8,
            start_time: std::time::SystemTime::now(),
        }
    }
}

struct ChangeUserAuthDriver {
    fixture: std::sync::Arc<ChangeUserAuthFixture>,
}

impl SessionDriver for ChangeUserAuthDriver {
    fn open_ctx(
        &self,
        _: u64,
        _: u32,
        _: u8,
        _: &str,
        _: Option<&TlsState>,
    ) -> ConnResult<std::sync::Arc<dyn TiDBContext>> {
        Ok(std::sync::Arc::new(ChangeUserAuthSession {
            fixture: std::sync::Arc::clone(&self.fixture),
        }))
    }
}

fn write_mysql_packet(stream: &mut std::net::TcpStream, sequence: u8, payload: &[u8]) {
    use std::io::Write;

    let len = payload.len();
    let header = [len as u8, (len >> 8) as u8, (len >> 16) as u8, sequence];
    stream.write_all(&header).unwrap();
    stream.write_all(payload).unwrap();
}

fn read_mysql_packet(stream: &mut std::net::TcpStream) -> Vec<u8> {
    use std::io::Read;

    let mut header = [0; 4];
    stream.read_exact(&mut header).unwrap();
    let len =
        usize::from(header[0]) | (usize::from(header[1]) << 8) | (usize::from(header[2]) << 16);
    let mut payload = vec![0; len];
    stream.read_exact(&mut payload).unwrap();
    payload
}

fn change_user_auth_account(
    user: &str,
    plugin: &str,
    password: &[u8],
    socket_mapping: &str,
) -> (String, ChangeUserAuthAccount) {
    (
        user.into(),
        ChangeUserAuthAccount {
            plugin: plugin.into(),
            password: password.to_vec(),
            socket_mapping: socket_mapping.into(),
        },
    )
}

fn change_user_auth_connection(
    capability: u32,
    unix_socket: bool,
    socket_os_user: &str,
    accounts: impl IntoIterator<Item = (String, ChangeUserAuthAccount)>,
) -> (
    std::sync::Arc<ClientConn>,
    std::net::TcpStream,
    std::sync::Arc<ChangeUserAuthFixture>,
) {
    use std::io::{Read, Write};
    use std::sync::Arc;

    let mut accounts = accounts
        .into_iter()
        .collect::<std::collections::HashMap<_, _>>();
    accounts.insert(
        "root".into(),
        ChangeUserAuthAccount {
            plugin: AUTH_NATIVE_PASSWORD.into(),
            password: Vec::new(),
            socket_mapping: String::new(),
        },
    );
    let fixture = Arc::new(ChangeUserAuthFixture {
        accounts,
        socket_os_user: socket_os_user.into(),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = crate::server::Server::new_test(
        crate::server::ServerConfig::default(),
        Arc::new(crate::runtime::CanonicalServerDriver),
    );
    server
        .set_connection_runtime(
            Arc::new(ChangeUserAuthDriver {
                fixture: Arc::clone(&fixture),
            }),
            Arc::new(crate::runtime::CanonicalConnectionDomain::new(domain)),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let (socket, _) = listener.accept().unwrap();
    let connection = newClientConn(
        server,
        Box::new(crate::runtime::TcpPacketIo::new(socket, 32 << 20).unwrap()),
        b"12345678901234567890".to_vec(),
        unix_socket,
    );
    let handshake = std::thread::spawn(move || {
        let mut header = [0; 4];
        peer.read_exact(&mut header).unwrap();
        let size =
            usize::from(header[0]) | (usize::from(header[1]) << 8) | (usize::from(header[2]) << 16);
        peer.read_exact(&mut vec![0; size]).unwrap();
        let mut response = capability.to_le_bytes().to_vec();
        response.extend_from_slice(&(64_u32 << 20).to_le_bytes());
        response.push(45);
        response.extend_from_slice(&[0; 23]);
        response.extend_from_slice(b"root\0\0");
        if capability & (1 << 19) != 0 {
            response.extend_from_slice(AUTH_NATIVE_PASSWORD.as_bytes());
            response.push(0);
        }
        write_mysql_packet(&mut peer, 1, &response);
        assert_eq!(read_mysql_packet(&mut peer)[0], 0x00);
        peer
    });
    connection.handshake().unwrap();
    let peer = handshake.join().unwrap();
    fixture.requests.lock().unwrap().clear();
    connection.useDB("test", &CancellationToken::new()).unwrap();
    (connection, peer, fixture)
}

fn change_user_payload(user: &str, auth: &[u8], plugin: Option<&str>) -> Vec<u8> {
    let mut payload = user.as_bytes().to_vec();
    payload.push(0);
    payload.push(auth.len() as u8);
    payload.extend_from_slice(auth);
    payload.extend_from_slice(&[0, 0, 0]);
    if let Some(plugin) = plugin {
        payload.extend_from_slice(plugin.as_bytes());
        payload.push(0);
    }
    payload
}

#[test]
fn TestChangeUserAuthSwitch() {
    struct Case {
        name: &'static str,
        plugin: &'static str,
        password: &'static [u8],
        switch_auth: &'static [u8],
        no_switch: bool,
        full_auth: Option<&'static [u8]>,
        omit_continuation: bool,
        denied: bool,
    }

    let cases = [
        Case {
            name: "native_empty",
            plugin: AUTH_NATIVE_PASSWORD,
            password: b"",
            switch_auth: b"",
            no_switch: false,
            full_auth: None,
            omit_continuation: false,
            denied: false,
        },
        Case {
            name: "native_empty_response",
            plugin: AUTH_NATIVE_PASSWORD,
            password: b"password",
            switch_auth: b"",
            no_switch: false,
            full_auth: None,
            omit_continuation: false,
            denied: true,
        },
        Case {
            name: "native_no_switch",
            plugin: AUTH_NATIVE_PASSWORD,
            password: b"password",
            switch_auth: b"",
            no_switch: true,
            full_auth: None,
            omit_continuation: false,
            denied: false,
        },
        Case {
            name: "sha2",
            plugin: AUTH_CACHING_SHA2_PASSWORD,
            password: b"password",
            switch_auth: b"sha2_scramble",
            no_switch: false,
            full_auth: Some(b"password"),
            omit_continuation: false,
            denied: false,
        },
        Case {
            name: "sha2_empty",
            plugin: AUTH_CACHING_SHA2_PASSWORD,
            password: b"",
            switch_auth: b"",
            no_switch: false,
            full_auth: None,
            omit_continuation: false,
            denied: false,
        },
        Case {
            name: "sha2_wrong_password",
            plugin: AUTH_CACHING_SHA2_PASSWORD,
            password: b"password",
            switch_auth: b"sha2_scramble",
            no_switch: false,
            full_auth: Some(b"wrong_password"),
            omit_continuation: false,
            denied: true,
        },
        Case {
            name: "sha2_read_error",
            plugin: AUTH_CACHING_SHA2_PASSWORD,
            password: b"password",
            switch_auth: b"sha2_scramble",
            no_switch: false,
            full_auth: None,
            omit_continuation: true,
            denied: true,
        },
        Case {
            name: "sm3",
            plugin: AUTH_TIDB_SM3_PASSWORD,
            password: b"password",
            switch_auth: b"sm3_scramble",
            no_switch: false,
            full_auth: Some(b"password"),
            omit_continuation: false,
            denied: false,
        },
        Case {
            name: "sm3_empty",
            plugin: AUTH_TIDB_SM3_PASSWORD,
            password: b"",
            switch_auth: b"",
            no_switch: false,
            full_auth: None,
            omit_continuation: false,
            denied: false,
        },
        Case {
            name: "sm3_read_error",
            plugin: AUTH_TIDB_SM3_PASSWORD,
            password: b"password",
            switch_auth: b"sm3_scramble",
            no_switch: false,
            full_auth: None,
            omit_continuation: true,
            denied: true,
        },
    ];

    for case in cases {
        for explicit_empty_plugin in [false, true] {
            let next_name = format!("{}_next", case.name);
            let (connection, mut peer, fixture) = change_user_auth_connection(
                CLIENT_PROTOCOL_41 | (1 << 15) | (1 << 19),
                false,
                "",
                [
                    change_user_auth_account(case.name, case.plugin, case.password, ""),
                    change_user_auth_account(&next_name, case.plugin, case.password, ""),
                ],
            );
            let old = connection.getCtx().unwrap().unwrap();
            if !case.no_switch {
                write_mysql_packet(&mut peer, 1, case.switch_auth);
                if let Some(full_auth) = case.full_auth {
                    write_mysql_packet(&mut peer, 3, full_auth);
                } else if case.omit_continuation {
                    peer.shutdown(std::net::Shutdown::Write).unwrap();
                }
            }
            let initial_auth = if case.no_switch {
                case.password
            } else {
                b"untrusted_initial_auth"
            };
            let presented_plugin = if case.no_switch {
                Some(case.plugin)
            } else if explicit_empty_plugin {
                Some("")
            } else {
                None
            };
            let result = connection.handleChangeUser(&change_user_payload(
                case.name,
                initial_auth,
                presented_plugin,
            ));
            if case.denied {
                if case.omit_continuation {
                    assert!(matches!(result, Err(ConnError::Io(_))), "{}", case.name);
                } else {
                    assert!(
                        matches!(result, Err(ConnError::AccessDenied { .. })),
                        "{}",
                        case.name
                    );
                }
                assert!(std::sync::Arc::ptr_eq(
                    &old,
                    &connection.getCtx().unwrap().unwrap()
                ));
                assert_eq!(connection.identity_snapshot().0, "root");
                assert_eq!(connection.identity_snapshot().1, "test");
            } else {
                result.unwrap();
                assert_eq!(connection.identity_snapshot().0, case.name);
                let request = fixture.requests.lock().unwrap().last().unwrap().clone();
                assert_eq!(request.identity.username, case.name);
                assert_eq!(request.identity.plugin, case.plugin);
                assert_eq!(request.auth_data, case.password);
            }

            if !case.no_switch {
                let mut expected = vec![0xfe];
                expected.extend_from_slice(case.plugin.as_bytes());
                expected.push(0);
                expected.extend_from_slice(b"12345678901234567890");
                expected.push(0);
                assert_eq!(read_mysql_packet(&mut peer), expected, "{}", case.name);
                if case.plugin != AUTH_NATIVE_PASSWORD && !case.switch_auth.is_empty() {
                    assert_eq!(read_mysql_packet(&mut peer), vec![1, 4], "{}", case.name);
                }
            }
            if !case.denied {
                assert_eq!(read_mysql_packet(&mut peer)[0], 0x00, "{}", case.name);
            }
            if case.denied || case.plugin == AUTH_NATIVE_PASSWORD {
                connection.Close().unwrap();
                continue;
            }

            // The negotiated plugin must complete SHA2/SM3 authentication on the next
            // change without sending another AuthSwitchRequest.
            connection.reset_packet_sequence_for_test();
            if !case.password.is_empty() {
                write_mysql_packet(&mut peer, 1, case.password);
            }
            connection
                .handleChangeUser(&change_user_payload(
                    &next_name,
                    case.switch_auth,
                    Some(case.plugin),
                ))
                .unwrap();
            assert_eq!(connection.identity_snapshot().0, next_name);
            let request = fixture.requests.lock().unwrap().last().unwrap().clone();
            assert_eq!(request.identity.username, next_name);
            assert_eq!(request.identity.plugin, case.plugin);
            assert_eq!(request.auth_data, case.password);
            if !case.password.is_empty() {
                assert_eq!(read_mysql_packet(&mut peer), vec![1, 4], "{}", case.name);
            }
            assert_eq!(read_mysql_packet(&mut peer)[0], 0x00, "{}", case.name);
            connection.Close().unwrap();
        }
    }
}

#[test]
fn TestChangeUserAuthSocket() {
    struct Protocol {
        capability: u32,
        plugin: Option<&'static str>,
    }
    struct Case {
        user: &'static str,
        auth: &'static [u8],
        unix_socket: bool,
        os_user: &'static str,
        denied: bool,
    }

    let protocols = [
        Protocol {
            capability: CLIENT_PROTOCOL_41 | (1 << 15),
            plugin: None,
        },
        Protocol {
            capability: CLIENT_PROTOCOL_41 | (1 << 15) | (1 << 19),
            plugin: Some(""),
        },
        Protocol {
            capability: CLIENT_PROTOCOL_41 | (1 << 15) | (1 << 19),
            plugin: None,
        },
        Protocol {
            capability: CLIENT_PROTOCOL_41 | (1 << 15) | (1 << 19),
            plugin: Some(AUTH_NATIVE_PASSWORD),
        },
    ];
    let cases = [
        Case {
            user: "socket_user",
            auth: b"socket_user",
            unix_socket: false,
            os_user: "",
            denied: true,
        },
        Case {
            user: "socket_user",
            auth: b"",
            unix_socket: false,
            os_user: "",
            denied: true,
        },
        Case {
            user: "socket_mapped",
            auth: b"socket_os_user",
            unix_socket: false,
            os_user: "",
            denied: true,
        },
        Case {
            user: "socket_user",
            auth: b"socket_user",
            unix_socket: true,
            os_user: "other_os_user",
            denied: true,
        },
        Case {
            user: "socket_user",
            auth: b"",
            unix_socket: true,
            os_user: "other_os_user",
            denied: true,
        },
        Case {
            user: "socket_mapped",
            auth: b"socket_os_user",
            unix_socket: true,
            os_user: "other_os_user",
            denied: true,
        },
        Case {
            user: "socket_user",
            auth: b"untrusted_client_data",
            unix_socket: true,
            os_user: "socket_user",
            denied: false,
        },
        Case {
            user: "socket_mapped",
            auth: b"",
            unix_socket: true,
            os_user: "socket_os_user",
            denied: false,
        },
    ];

    for protocol in protocols {
        for case in &cases {
            let (connection, mut peer, fixture) = change_user_auth_connection(
                protocol.capability,
                case.unix_socket,
                case.os_user,
                [
                    change_user_auth_account("socket_user", AUTH_SOCKET, b"", ""),
                    change_user_auth_account("socket_mapped", AUTH_SOCKET, b"", "socket_os_user"),
                ],
            );
            let old = connection.getCtx().unwrap().unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            let result = connection.handleChangeUser(&change_user_payload(
                case.user,
                case.auth,
                protocol.plugin,
            ));
            if case.denied {
                assert!(
                    matches!(result, Err(ConnError::AccessDenied { .. })),
                    "{} unix={}",
                    case.user,
                    case.unix_socket
                );
                assert!(std::sync::Arc::ptr_eq(
                    &old,
                    &connection.getCtx().unwrap().unwrap()
                ));
                assert_eq!(connection.identity_snapshot().0, "root");
                assert_eq!(connection.identity_snapshot().1, "test");
            } else {
                result.unwrap();
                assert_eq!(connection.identity_snapshot().0, case.user);
                assert_eq!(read_mysql_packet(&mut peer)[0], 0x00);
            }
            if case.unix_socket {
                let request = fixture.requests.lock().unwrap().last().unwrap().clone();
                assert_eq!(request.identity.username, case.user);
                assert_eq!(request.identity.plugin, AUTH_SOCKET);
                assert!(request.auth_data.is_empty());
            } else {
                assert!(fixture.requests.lock().unwrap().is_empty());
            }
            connection.Close().unwrap();
        }
    }
}

struct ResourceGroupSession {
    state: std::sync::Mutex<SessionState>,
}

impl ResourceGroupSession {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(SessionState {
                status: 0x0002,
                resource_group: "default".into(),
                ..SessionState::default()
            }),
        }
    }

    fn move_resource_group(&self, resource_group: &str) {
        let mut state = self.state.lock().unwrap();
        if state.resource_group == resource_group {
            return;
        }
        // The real SessionVars resource-group setter owns this transition.
        unsafe {
            let gauge = (&*std::ptr::addr_of!(astersql_metrics::server::ConnGauge))
                .as_ref()
                .expect("connection gauge initialized");
            gauge
                .with_label_values(&[state.resource_group.as_str()])
                .dec();
            gauge.with_label_values(&[resource_group]).inc();
        }
        state.resource_group = resource_group.into();
    }
}

impl TiDBContext for ResourceGroupSession {
    fn state(&self) -> SessionState {
        self.state.lock().unwrap().clone()
    }

    fn set_connection_status(&self, _: i32) {}

    fn wait_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(28_800)
    }

    fn in_transaction(&self) -> bool {
        false
    }

    fn auth_plugin_for_user(&self, _: &str, _: &str) -> ConnResult<String> {
        Ok(AUTH_NATIVE_PASSWORD.into())
    }

    fn authenticate(&self, request: &AuthRequest) -> ConnResult<()> {
        let resource_group = match request.identity.username.as_str() {
            "root" => "default",
            "u_rg" => "rg_test",
            user => {
                return Err(ConnError::AccessDenied {
                    user: user.into(),
                    host: request.identity.hostname.clone(),
                });
            }
        };
        self.move_resource_group(resource_group);
        Ok(())
    }

    fn set_compression(&self, _: CompressionAlgorithm, _: i32) {}

    fn set_process_info(&self, _: &str, _: u8) {}

    fn clear_process_info(&self) {}

    fn is_connection_admin(&self) -> bool {
        true
    }

    fn execute_init_connect(&self, _: &str) -> ConnResult<()> {
        Ok(())
    }

    fn use_db(&self, database: &str, _: &CancellationToken) -> ConnResult<()> {
        if database == "no_such_db" {
            Err(ConnError::Session("unknown database no_such_db".into()))
        } else {
            Ok(())
        }
    }

    fn execute_query(
        &self,
        _: &str,
        _: bool,
        _: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        Ok(Vec::new())
    }

    fn field_list(&self, _: &str, _: &str) -> ConnResult<Vec<ColumnInfo>> {
        Ok(Vec::new())
    }

    fn prepare_statement(&self, _: &str, _: &CancellationToken) -> ConnResult<PreparedMetadata> {
        Err(ConnError::UnsupportedCommand(Command::StmtPrepare as u8))
    }

    fn execute_prepared_statement(
        &self,
        _: u32,
        _: &[crate::conn_stmt::BinaryParam],
        _: &CancellationToken,
    ) -> ConnResult<QueryResult> {
        Err(ConnError::UnsupportedCommand(Command::StmtExecute as u8))
    }

    fn close_prepared_statement(&self, _: u32) -> ConnResult<()> {
        Ok(())
    }

    fn execute_command(
        &self,
        _: Command,
        _: &[u8],
        _: &CancellationToken,
    ) -> ConnResult<Option<QueryResult>> {
        Ok(None)
    }

    fn change_user(&self, _: &[u8], _: &CancellationToken) -> ConnResult<()> {
        Ok(())
    }

    fn reset_connection(&self, _: &CancellationToken) -> ConnResult<()> {
        self.move_resource_group("default");
        Ok(())
    }

    fn cancel(&self) {}

    fn close(&self) -> ConnResult<()> {
        Ok(())
    }

    fn last_statement(&self) -> String {
        String::new()
    }

    fn process_snapshot(&self) -> SessionProcessSnapshot {
        SessionProcessSnapshot {
            sql: String::new(),
            command: Command::Sleep as u8,
            start_time: std::time::SystemTime::now(),
        }
    }
}

struct ResourceGroupSessionDriver;

impl SessionDriver for ResourceGroupSessionDriver {
    fn open_ctx(
        &self,
        _: u64,
        _: u32,
        _: u8,
        _: &str,
        _: Option<&TlsState>,
    ) -> ConnResult<std::sync::Arc<dyn TiDBContext>> {
        Ok(std::sync::Arc::new(ResourceGroupSession::new()))
    }
}

fn resource_group_change_user_connection() -> (std::sync::Arc<ClientConn>, std::net::TcpStream) {
    use std::io::{Read, Write};
    use std::sync::Arc;
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = crate::server::Server::new_test(
        crate::server::ServerConfig::default(),
        Arc::new(crate::runtime::CanonicalServerDriver),
    );
    server
        .set_connection_runtime(
            Arc::new(ResourceGroupSessionDriver),
            Arc::new(crate::runtime::CanonicalConnectionDomain::new(domain)),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (socket, _) = listener.accept().unwrap();
    let connection = newClientConn(
        server,
        Box::new(crate::runtime::TcpPacketIo::new(socket, 32 << 20).unwrap()),
        vec![7; 20],
        false,
    );
    let handshake = std::thread::spawn(move || {
        let mut header = [0; 4];
        peer.read_exact(&mut header).unwrap();
        let size =
            usize::from(header[0]) | (usize::from(header[1]) << 8) | (usize::from(header[2]) << 16);
        peer.read_exact(&mut vec![0; size]).unwrap();
        let capability = CLIENT_PROTOCOL_41 | (1 << 19);
        let mut response = capability.to_le_bytes().to_vec();
        response.extend_from_slice(&(64_u32 << 20).to_le_bytes());
        response.push(45);
        response.extend_from_slice(&[0; 23]);
        response.extend_from_slice(b"root\0\0mysql_native_password\0");
        peer.write_all(&[response.len() as u8, 0, 0, 1]).unwrap();
        peer.write_all(&response).unwrap();
        peer
    });
    connection.handshake().unwrap();
    (connection, handshake.join().unwrap())
}

fn set_connection_gauge(resource_group: &str, value: f64) {
    unsafe {
        (&*std::ptr::addr_of!(astersql_metrics::server::ConnGauge))
            .as_ref()
            .expect("connection gauge initialized")
            .with_label_values(&[resource_group])
            .set(value);
    }
}

fn connection_gauge(resource_group: &str) -> f64 {
    unsafe {
        (&*std::ptr::addr_of!(astersql_metrics::server::ConnGauge))
            .as_ref()
            .expect("connection gauge initialized")
            .with_label_values(&[resource_group])
            .get()
    }
}

#[test]
fn TestChangeUserAndResetSessionResourceGroupCounter() {
    unsafe {
        astersql_metrics::metrics::InitMetrics().expect("initialize connection gauge");
    }
    let (connection, _peer) = resource_group_change_user_connection();
    set_connection_gauge("default", 1.0);
    set_connection_gauge("rg_test", 0.0);
    let require_counter = |rg_test, default_group| {
        assert_eq!(connection_gauge("rg_test"), rg_test);
        assert_eq!(connection_gauge("default"), default_group);
    };
    let change_user = |user: &str, database: &str| {
        let mut packet = vec![Command::ChangeUser as u8];
        packet.extend_from_slice(user.as_bytes());
        packet.extend_from_slice(&[0, 0]);
        packet.extend_from_slice(database.as_bytes());
        packet.extend_from_slice(&[0, 0, 0]);
        connection.dispatch(&packet)
    };

    change_user("root", "test").unwrap();
    require_counter(0.0, 1.0);

    change_user("u_rg", "").unwrap();
    require_counter(1.0, 0.0);
    connection
        .dispatch(&[Command::ResetConnection as u8])
        .unwrap();
    require_counter(0.0, 1.0);

    change_user("u_rg", "").unwrap();
    require_counter(1.0, 0.0);
    change_user("u_rg", "").unwrap();
    require_counter(1.0, 0.0);

    assert!(change_user("u_rg", "no_such_db").is_err());
    assert_eq!(connection.identity_snapshot().0, "u_rg");
    require_counter(1.0, 0.0);

    assert!(change_user("no_such_user", "").is_err());
    assert_eq!(connection.identity_snapshot().0, "u_rg");
    require_counter(1.0, 0.0);

    change_user("root", "").unwrap();
    require_counter(0.0, 1.0);
    connection.Close().unwrap();
}

#[test]
fn change_user_auth_failure_restores_old_session() {
    let (connection, _peer) = change_user_connection();
    let old = connection.getCtx().unwrap().unwrap();
    let result = connection.dispatch(b"\x11missing_user\0\0new_db\0\0\0");
    assert!(
        matches!(result, Err(ConnError::AccessDenied { user, .. }) if user == "missing_user"),
        "authentication must run before selecting the new database"
    );
    assert!(std::sync::Arc::ptr_eq(
        &old,
        &connection.getCtx().unwrap().unwrap()
    ));
    assert_eq!(old.user_identity().unwrap(), "root@%");
    let (user, database, _) = connection.identity_snapshot();
    assert_eq!(user, "root");
    assert_eq!(database, "old_db");
    let results = old
        .execute_query("SELECT id FROM preserved", false, &CancellationToken::new())
        .unwrap();
    assert_eq!(results[0].rows[0][0].encode_text(), Some(b"37".to_vec()));
    connection.Close().unwrap();
}

#[test]
fn change_user_malformed_packet_preserves_identity() {
    let (connection, _peer) = change_user_connection();
    let old = connection.getCtx().unwrap().unwrap();
    for packet in [
        b"\x11new_user\0".as_slice(),
        b"\x11new_user\0\x05x".as_slice(),
    ] {
        assert!(matches!(
            connection.dispatch(packet),
            Err(ConnError::MalformedPacket(_))
        ));
        assert!(std::sync::Arc::ptr_eq(
            &old,
            &connection.getCtx().unwrap().unwrap()
        ));
        assert_eq!(connection.identity_snapshot().0, "root");
        assert_eq!(connection.identity_snapshot().1, "old_db");
    }
    connection.Close().unwrap();
}

#[test]
fn change_user_plugin_exchange_failure_preserves_old_session() {
    let (connection, peer) = change_user_connection();
    let old = connection.getCtx().unwrap().unwrap();
    peer.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(matches!(
        connection.dispatch(b"\x11root\0\0old_db\0\0\0unknown\0"),
        Err(ConnError::Io(_))
    ));
    assert!(std::sync::Arc::ptr_eq(
        &old,
        &connection.getCtx().unwrap().unwrap()
    ));
    assert_eq!(connection.identity_snapshot().0, "root");
    old.execute_query("SELECT id FROM preserved", false, &CancellationToken::new())
        .unwrap();
    connection.Close().unwrap();
}

#[test]
fn change_user_success_replaces_and_closes_old_session() {
    let (connection, _peer) = change_user_connection();
    let old = connection.getCtx().unwrap().unwrap();
    connection.dispatch(b"\x11root\0\0old_db\0\0\0").unwrap();
    let new = connection.getCtx().unwrap().unwrap();
    assert!(!std::sync::Arc::ptr_eq(&old, &new));
    assert!(
        old.execute_query("SELECT 1", false, &CancellationToken::new())
            .is_err()
    );
    let result = new
        .execute_query("SELECT id FROM preserved", false, &CancellationToken::new())
        .unwrap();
    assert_eq!(result[0].rows[0][0].encode_text(), Some(b"37".to_vec()));
    connection.Close().unwrap();
}

#[test]
fn canonical_long_data_limit_is_deferred_to_execute_and_encoded_as_1153() {
    use std::io::Read;
    fn packet(peer: &mut std::net::TcpStream) -> Vec<u8> {
        let mut header = [0; 4];
        peer.read_exact(&mut header).unwrap();
        let len = header[0] as usize | (header[1] as usize) << 8 | (header[2] as usize) << 16;
        let mut data = vec![0; len];
        peer.read_exact(&mut data).unwrap();
        data
    }
    let (connection, mut peer) = change_user_connection_with_packet_limit(1024);
    peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let context = connection.getCtx().unwrap().unwrap();
    let cancel = CancellationToken::new();
    assert_eq!(context.max_allowed_packet().unwrap(), 1024);
    connection
        .handleStmt(Command::StmtPrepare, b"select ?, ?", &cancel)
        .unwrap();
    let id = loop {
        let data = packet(&mut peer);
        if data.len() == 12 && data[0] == 0 {
            break u32::from_le_bytes(data[1..5].try_into().unwrap());
        }
    };
    for parameter in [0u16, 1] {
        let mut data = id.to_le_bytes().to_vec();
        data.extend_from_slice(&parameter.to_le_bytes());
        data.resize(1030, b'a');
        connection
            .handleStmt(Command::StmtSendLongData, &data, &cancel)
            .unwrap();
    }
    let mut data = id.to_le_bytes().to_vec();
    data.extend_from_slice(&[0, 0, b'c']);
    connection
        .handleStmt(Command::StmtSendLongData, &data, &cancel)
        .unwrap();
    let mut execute = id.to_le_bytes().to_vec();
    execute.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0]);
    let error = connection
        .handleStmt(Command::StmtExecute, &execute, &cancel)
        .unwrap_err();
    assert_eq!(error, ConnError::NetPacketTooLarge);
    connection.writeError(&error).unwrap();
    connection.flush().unwrap();
    let error_packet = loop {
        let data = packet(&mut peer);
        if data[0] == 0xff {
            break data;
        }
    };
    assert_eq!(
        u16::from_le_bytes(error_packet[1..3].try_into().unwrap()),
        1153
    );
    assert_eq!(&error_packet[4..9], b"08S01");
    // Both buffers and the flag were reset: a following EXECUTE returns fresh values.
    execute.truncate(4);
    execute.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 253, 0, 253, 0, 1, b'x', 1, b'y']);
    connection
        .handleStmt(Command::StmtExecute, &execute, &cancel)
        .unwrap();
    // Column count, two column definitions, metadata EOF, then a binary row.
    for _ in 0..4 {
        packet(&mut peer);
    }
    assert_eq!(packet(&mut peer), vec![0, 0, 1, b'x', 1, b'y']);
    connection.Close().unwrap();
}

fn assert_session_error_packet(
    message: &str,
    expected_code: u16,
    expected_state: &[u8; 5],
    expected_message: &str,
) {
    use std::io::{Read, Write};
    use std::sync::Arc;

    struct ErrorPacketDomain;

    impl ConnectionDomain for ErrorPacketDomain {
        fn next_connection_id(&self) -> u64 {
            1
        }

        fn release_connection_id(&self, _: u64) {}
    }

    struct ErrorPacketServer(Arc<ErrorPacketDomain>);

    impl ConnectionServer for ErrorPacketServer {
        fn register_connection(&self, _: Arc<ClientConn>) -> ConnResult<()> {
            Ok(())
        }

        fn unregister_connection(&self, _: u64) {}

        fn connection_count(&self) -> usize {
            0
        }

        fn config(&self) -> ServerConfig {
            ServerConfig {
                capability: CLIENT_PROTOCOL_41,
                default_collation: 45,
                server_version: "test".into(),
                default_auth_plugin: AUTH_NATIVE_PASSWORD.into(),
                require_secure_transport: false,
                init_connect: String::new(),
                max_connections: 1,
            }
        }

        fn driver(&self) -> Arc<dyn SessionDriver> {
            unreachable!("error packet encoding does not open a session")
        }

        fn domain(&self) -> Arc<dyn ConnectionDomain> {
            self.0.clone()
        }

        fn is_shutdown(&self) -> bool {
            false
        }

        fn is_healthy(&self) -> bool {
            true
        }

        fn connection_active(&self, _: u64) {}

        fn connection_closed(&self, _: u64, _: &str) {}
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (socket, _) = listener.accept().unwrap();
    let connection = newClientConn(
        Arc::new(ErrorPacketServer(Arc::new(ErrorPacketDomain))),
        Box::new(crate::runtime::TcpPacketIo::new(socket, 1024).unwrap()),
        vec![7; 20],
        false,
    );
    let response = handshake_response_packet(CLIENT_PROTOCOL_41, &[], 0);
    peer.write_all(&[response.len() as u8, 0, 0, 0]).unwrap();
    peer.write_all(&response).unwrap();
    connection
        .readOptionalSSLRequestAndHandshakeResponse()
        .unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    connection
        .writeError(&ConnError::Session(message.into()))
        .unwrap();
    let packet = loop {
        let mut header = [0; 4];
        peer.read_exact(&mut header).unwrap();
        let len = header[0] as usize | (header[1] as usize) << 8 | (header[2] as usize) << 16;
        let mut packet = vec![0; len];
        peer.read_exact(&mut packet).unwrap();
        if packet[0] == 0xff {
            break packet;
        }
    };
    assert_eq!(packet[0], 0xff);
    assert_eq!(
        u16::from_le_bytes(packet[1..3].try_into().unwrap()),
        expected_code
    );
    assert_eq!(&packet[4..9], expected_state);
    assert_eq!(&packet[9..], expected_message.as_bytes());
    connection.Close().unwrap();
}

#[test]
fn materialized_view_maintenance_error_packets() {
    for (code, message) in [
        (
            8182,
            "materialized view advisory lock conflict: another purge or materialized view cutover is running for materialized view log on test.t_mv_source_info, please retry later",
        ),
        (
            8183,
            "refresh materialized view test.mv_source_info fast: input log baseline has changed; run COMPLETE refresh to rebuild it",
        ),
        (
            8183,
            "refresh materialized view test.mv_source_info fast: source has no materialized view log; cannot perform FAST refresh",
        ),
    ] {
        assert_session_error_packet(
            &format!("[executor:{code}]{message}"),
            code,
            b"HY000",
            message,
        );
    }
}

#[test]
fn ttl_import_precheck_error_is_encoded_as_8173() {
    let message = "[executor:8173]PreCheck failed: target table has TTL enabled, please disable TTL before IMPORT INTO";
    assert_session_error_packet(message, 8173, b"HY000", message);
}

#[test]
fn missing_geometry_function_packet_matches_go_message() {
    assert_session_error_packet(
        "[expression:1305]FUNCTION geometry_function_names.point does not exist",
        1305,
        b"42000",
        "FUNCTION geometry_function_names.point does not exist",
    );
    assert_session_error_packet(
        "[expression:1305]FUNCTION unknown column.point does not exist",
        1305,
        b"42000",
        "FUNCTION unknown column.point does not exist",
    );
}

#[test]
fn diagnostic_mode_error_is_encoded_as_1836() {
    assert_session_error_packet(
        "[planner:1836]Running in read-only mode",
        1836,
        b"HY000",
        "Running in read-only mode",
    );
}

fn prepare_retry_statement(
    cc: &ClientConn,
    packets: &std::sync::Mutex<crate::conn_stmt_test::ResponseWriteFault>,
) -> Vec<u8> {
    packets.lock().unwrap().packets.clear();
    cc.dispatch(b"\x16select a from response_t order by a")
        .unwrap();
    let mut execute = vec![Command::StmtExecute as u8];
    execute.extend_from_slice(&packets.lock().unwrap().packets[0][1..5]);
    execute.extend_from_slice(&[0, 1, 0, 0, 0]);
    execute
}

fn retry_warnings(context: &dyn TiDBContext) -> Vec<Vec<Value>> {
    let mut results = context
        .execute_query("show warnings", false, &CancellationToken::new())
        .unwrap();
    results.pop().unwrap().rows
}

fn timeout_warning() -> Vec<Value> {
    vec![
        Value::Text("Error".into()),
        Value::Text("9012".into()),
        Value::Text("TiFlash server timeout".into()),
    ]
}

#[test]
fn TestStmtRetryWarningHandling() {
    use crate::conn_stmt_test::sql_response_connection_with_capability;

    let cases = [
        (
            "text success retains parser warning",
            false,
            false,
            false,
            2,
        ),
        ("prepared success", true, false, false, 1),
        ("text failed fallback omits timeout", false, true, false, 1),
        (
            "prepared failed fallback retains timeout",
            true,
            true,
            false,
            2,
        ),
        (
            "text nonfinal fallback omits timeout",
            false,
            false,
            true,
            1,
        ),
    ];
    for (name, prepared, fail, multi, wanted) in cases {
        let (cc, _peer, packets) = sql_response_connection_with_capability(1 << 16);
        cc.dispatch(b"\x03set @@tidb_allow_fallback_to_tikv='tiflash'")
            .unwrap();
        let ctx = cc.getCtx().unwrap().unwrap();
        let command = if prepared {
            prepare_retry_statement(&cc, &packets)
        } else if multi {
            b"\x03select /*+ unknown_hint() */ 1; select 2".to_vec()
        } else {
            b"\x03select /*+ unknown_hint() */ 1".to_vec()
        };
        ctx.stmt_retry_fault_for_test("Execute", vec![1], if fail { vec![2] } else { vec![] });
        let execution = cc.dispatch(&command);
        if fail {
            assert_eq!(
                execution,
                Err(ConnError::Session(
                    "injected fallback execution failure".into()
                )),
                "{name}"
            );
        } else {
            execution.unwrap();
        }
        let events = ctx.result_events_for_test();
        let engines: Vec<_> = events
            .iter()
            .filter_map(|event| event.strip_prefix("TiFlash "))
            .collect();
        if multi {
            assert_eq!(engines, ["enabled", "disabled", "enabled"], "{name}");
        } else {
            assert_eq!(engines, ["enabled", "disabled"], "{name}");
        }
        let warnings = retry_warnings(ctx.as_ref());
        assert_eq!(warnings.len(), wanted, "{name}: {warnings:?}");
        let has_timeout = prepared || (!fail && !multi);
        assert_eq!(
            warnings.last() == Some(&timeout_warning()),
            has_timeout,
            "{name}"
        );
        if !prepared {
            assert!(
                matches!(&warnings[0][2], Value::Text(message) if message.to_lowercase().contains("hint")),
                "{name}: {warnings:?}"
            );
        }
        assert!(ctx.tiflash_enabled_for_test(), "{name}");
        cc.Close().unwrap();
    }
}

#[test]
fn TestTiFlashFallback() {
    use crate::conn_stmt_test::sql_response_connection_with_capability;

    let (cc, _peer, packets) = sql_response_connection_with_capability(0);
    let ctx = cc.getCtx().unwrap().unwrap();
    let execute = prepare_retry_statement(&cc, &packets);
    let text = b"\x03select a from response_t order by a";
    let timeout = Err(ConnError::TiFlashServerTimeout(
        "TiFlash server timeout".into(),
    ));

    ctx.stmt_retry_fault_for_test("Next", vec![1], vec![]);
    assert_eq!(cc.dispatch(&execute), timeout);
    assert!(ctx.tiflash_enabled_for_test());

    cc.dispatch(b"\x03set @@tidb_allow_fallback_to_tikv='tiflash'")
        .unwrap();
    for command in [&execute[..], text.as_slice()] {
        ctx.stmt_retry_fault_for_test("Next", vec![1], vec![]);
        cc.dispatch(command).unwrap();
        assert_eq!(
            &ctx.result_events_for_test()[..3],
            ["Next", "Close", "Next"]
        );
        assert_eq!(retry_warnings(ctx.as_ref()), [timeout_warning()]);
        assert!(ctx.tiflash_enabled_for_test());

        // A replay would succeed after this one-shot failure, masking the error.
        ctx.stmt_retry_fault_for_test("Next", vec![2], vec![]);
        packets.lock().unwrap().packets.clear();
        assert_eq!(cc.dispatch(command), timeout);
        assert!(!packets.lock().unwrap().packets.is_empty());
        assert_eq!(ctx.result_events_for_test(), ["Next", "Next", "Close"]);
        assert!(ctx.tiflash_enabled_for_test());
    }

    let mut cursor = execute.clone();
    cursor[5] = 1;
    ctx.stmt_retry_fault_for_test("Next", vec![1], vec![]);
    cc.dispatch(&cursor).unwrap();
    let mut fetch = vec![Command::StmtFetch as u8];
    fetch.extend_from_slice(&execute[1..5]);
    fetch.extend_from_slice(&1_u32.to_le_bytes());
    assert_eq!(cc.dispatch(&fetch), timeout);
    assert_eq!(ctx.result_events_for_test(), ["Next"]);
    assert!(ctx.tiflash_enabled_for_test());

    cc.dispatch(b"\x03set @@tidb_isolation_read_engines='tikv'")
        .unwrap();
    ctx.stmt_retry_fault_for_test("Next", vec![1], vec![]);
    cc.dispatch(&execute).unwrap();
    assert!(!ctx.tiflash_enabled_for_test());
    cc.Close().unwrap();
}

#[test]
fn database_read_only_errors_preserve_codes_and_strip_internal_class() {
    for (prefix, code, message) in [
        ("[schema:3989]", 3989, "Schema 'ro' is in read only mode."),
        (
            "[ddl:3552]",
            3552,
            "Access to system schema 'mysql' is rejected.",
        ),
    ] {
        assert_session_error_packet(&format!("{prefix}{message}"), code, b"HY000", message);
    }
}

#[test]
#[allow(non_snake_case)]
fn TestConnCopRPCExecutionTimeout() {
    use astersql_kv as kv;
    use astersql_store_mockstore_mockstorage::{KVStore, NewMockStorage};
    use astersql_util_sqlkiller::sqlkiller::{MaxExecTimeExceeded, SQLKiller};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct InlineCop {
        connection_id: u64,
        killer: Arc<SQLKiller>,
        timed_out: bool,
        sent: Arc<AtomicBool>,
    }

    struct Fetch(Option<(Arc<SQLKiller>, bool, Arc<AtomicBool>)>);

    impl kv::Client for InlineCop {
        fn IsRequestTypeSupported(&self, tp: i64, _: i64) -> bool {
            tp == kv::ReqTypeDAG
        }
        fn Send(
            &self,
            _: &kv::Context,
            request: &kv::Request,
            _: &dyn std::any::Any,
            _: &kv::ClientSendOption,
        ) -> Option<Box<dyn kv::Response>> {
            assert_eq!(request.Tp, kv::ReqTypeDAG);
            assert_eq!(request.ConnID, self.connection_id);
            Some(Box::new(Fetch(Some((
                self.killer.clone(),
                self.timed_out,
                self.sent.clone(),
            )))))
        }
    }

    impl kv::Response for Fetch {
        fn Next(
            &mut self,
            ctx: &kv::Context,
        ) -> Result<Option<Box<dyn kv::ResultSubset>>, kv::errors::SharedError> {
            // Like the inline Cop worker, dispatch on the first fetch, after the kill check.
            if let Some((killer, timed_out, sent)) = self.0.take()
                && !sent.swap(true, Ordering::SeqCst)
            {
                if timed_out {
                    killer.SendKillSignal(MaxExecTimeExceeded);
                }
                ctx.cancel();
                assert!(ctx.is_cancelled());
                return Err(kv::errors::New("context canceled"));
            }
            Ok(None)
        }
        fn Close(&mut self) -> Result<(), kv::errors::SharedError> {
            Ok(())
        }
    }

    for timed_out in [false, true] {
        let storage =
            Arc::try_unwrap(NewMockStorage(KVStore::NewMemoryWithWallClockTSO(), None).unwrap())
                .ok()
                .unwrap();
        let client = storage.canonical_client.clone();
        let domain = Arc::new(astersql_domain::Domain::new(
            storage,
            Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
            astersql_domain::DomainConfig {
                schema_lease: Duration::ZERO,
                stats_lease: Duration::ZERO,
                ..Default::default()
            },
        ));
        domain.init().unwrap();
        let session = astersql_session::runtime::BootstrapCanonicalDomain(domain.clone()).unwrap();
        session
            .execute("create table test.cop_rpc_timeout (v int)")
            .unwrap();
        session
            .execute("insert into test.cop_rpc_timeout values (1)")
            .unwrap();
        let (conn, _peer, packets) =
            crate::conn_stmt_test::sql_response_connection_in_domain(domain.clone(), 0);
        let sent = Arc::new(AtomicBool::new(false));
        client.SetClient(Arc::new(InlineCop {
            connection_id: conn.connection_id(),
            killer: conn.openSession().unwrap().sql_killer_for_test().unwrap(),
            timed_out,
            sent: sent.clone(),
        }));
        // The Rust canonical TableReader selects the lazy Cop path for prepared scans.
        packets.lock().unwrap().packets.clear();
        conn.dispatch(b"\x16select /*+ MAX_EXECUTION_TIME(100000) */ v from test.cop_rpc_timeout")
            .unwrap();
        let mut execute = vec![Command::StmtExecute as u8];
        execute.extend_from_slice(&packets.lock().unwrap().packets[0][1..5]);
        execute.extend_from_slice(&[0, 1, 0, 0, 0]);
        let err = conn.dispatch(&execute).unwrap_err();
        assert!(
            sent.load(Ordering::SeqCst),
            "Cop request did not reach fetch"
        );
        if timed_out {
            assert_eq!(mysql_error_code_and_state(&err).0, 3024, "{err}");
        } else {
            assert!(err.to_string().contains("context canceled"), "{err}");
        }
        conn.dispatch(&execute).unwrap();
        conn.Close().unwrap();
        domain.close();
    }
}

#[test]
#[allow(non_snake_case)]
fn TestAuthSessionTokenPlugin() {
    use crate::runtime::{BootstrapAuthMode, ConcreteSessionDriver};
    use astersql_sessionctx_sessionstates as sessionstates;

    use astersql_util::misc::{CreateCertificates, PublicKeyAlgorithm, SignatureAlgorithm};
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    CreateCertificates(
        &cert,
        &key,
        2048,
        PublicKeyAlgorithm::Rsa,
        SignatureAlgorithm::Unspecified,
    )
    .unwrap();
    sessionstates::SetKeyPath(key.to_string_lossy().into_owned());
    sessionstates::SetCertPath(cert.to_string_lossy().into_owned());

    let (domain, mut admin) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    for account in ["'testuser'@'%'", "'TESTUSER'@'%'", "'testuser'@'192.0.2.2'"] {
        admin
            .execute(&format!(
                "CREATE USER {account} IDENTIFIED WITH mysql_native_password BY 'password'"
            ))
            .unwrap();
    }
    admin.SetAuthenticatedIdentity("testuser".into(), "localhost".into(), "%".into(), false);
    let mut rows = admin.execute("SHOW SESSION STATES").unwrap();
    let token = rows[0].Next().unwrap().unwrap()[1].as_bytes().to_vec();
    sessionstates::ValidateSessionToken(&token, "testuser", "%").unwrap();
    let driver = ConcreteSessionDriver::new_for_test(
        domain,
        BootstrapAuthMode::BootstrapRootAndNativeAccounts,
    );
    for (id, name, host, allowed) in [
        (701, "testuser", "localhost", true),
        (702, "testuser", "192.0.2.1", true),
        (703, "TESTUSER", "localhost", false),
        (704, "testuser", "192.0.2.2", false),
    ] {
        let context = driver.open_ctx(id, 0, 45, "", None).unwrap();
        let request = AuthRequest {
            identity: AuthIdentity {
                username: name.into(),
                hostname: host.into(),
                plugin: AUTH_TIDB_SESSION_TOKEN.into(),
            },
            auth_data: token.clone(),
            salt: vec![],
            tls_state: None,
            attributes: Default::default(),
        };
        let result = context.authenticate(&request);
        if allowed {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(ConnError::AccessDenied { .. })));
        }
        context.close().unwrap();
    }
    sessionstates::ResetSigningCertForTest();
}

#[test]
fn mysql_error_code_and_state_coexist_settings_and_stmt_mappings() {
    assert_eq!(
        mysql_error_code_and_state(&ConnError::Session(
            "Unknown or incorrect time zone: 'Mars/Phobos'".into()
        )),
        (1298, b"HY000")
    );
    assert_eq!(
        mysql_error_code_and_state(&ConnError::Session(
            "Variable 'sql_mode' can't be set to the value of 'INVALID_MODE'".into()
        )),
        (1231, b"42000")
    );
    assert_eq!(
        mysql_error_code_and_state(&ConnError::Session(
            "prepared statement 42 not found".into()
        )),
        (1243, b"HY000")
    );
}

#[test]
fn mysql_prepared_cast_signed_returns_longlong_metadata_and_binary_row() {
    fn parse_lenenc_str(pkt: &[u8], pos: &mut usize) -> String {
        let len = usize::from(pkt[*pos]);
        *pos += 1;
        let out = std::str::from_utf8(&pkt[*pos..*pos + len])
            .unwrap()
            .to_owned();
        *pos += len;
        out
    }

    fn assert_signed_longlong_col(pkt: &[u8], expected_name: &str) {
        let mut pos = 0;
        let catalog = parse_lenenc_str(pkt, &mut pos);
        let schema = parse_lenenc_str(pkt, &mut pos);
        let table = parse_lenenc_str(pkt, &mut pos);
        let org_table = parse_lenenc_str(pkt, &mut pos);
        let name = parse_lenenc_str(pkt, &mut pos);
        let org_name = parse_lenenc_str(pkt, &mut pos);
        assert_eq!(catalog, "def");
        assert_eq!(schema, "");
        assert_eq!(table, "");
        assert_eq!(org_table, "");
        assert_eq!(name, expected_name);
        assert_eq!(org_name, "");
        assert_eq!(pkt[pos], 0x0c);
        pos += 1;
        let charset = u16::from_le_bytes(pkt[pos..pos + 2].try_into().unwrap());
        let length = u32::from_le_bytes(pkt[pos + 2..pos + 6].try_into().unwrap());
        let type_code = pkt[pos + 6];
        let flags = u16::from_le_bytes(pkt[pos + 7..pos + 9].try_into().unwrap());
        let decimals = pkt[pos + 9];
        assert_eq!(charset, 63, "expected binary charset 63");
        // Go TiDB parser sets Flen = 22 for CAST(... AS SIGNED) (MySQL 8.0 uses 21).
        assert_eq!(length, 22, "expected TiDB signed BIGINT display length 22");
        assert_eq!(type_code, 0x08, "expected MYSQL_TYPE_LONGLONG (8)");
        assert_eq!(flags & 0x0020, 0, "expected signed (no UNSIGNED_FLAG)");
        assert_ne!(flags & 0x0080, 0, "expected BINARY_FLAG (0x80)");
        assert_eq!(decimals, 0, "expected decimals 0");
    }

    let (domain, _native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let (conn, _peer, packets) =
        crate::conn_stmt_test::sql_response_connection_in_domain(domain.clone(), 0);

    // 1) COM_STMT_PREPARE: SELECT CAST(? AS SIGNED) AS v
    packets.lock().unwrap().packets.clear();
    conn.dispatch(b"\x16SELECT CAST(? AS SIGNED) AS v").unwrap();
    let stmt_id = {
        let pkts = packets.lock().unwrap();
        // PREPARE_OK, param_def, EOF, col_def, EOF
        assert_eq!(pkts.packets.len(), 5, "unexpected prepare packet count");
        let ok = &pkts.packets[0];
        assert_eq!(ok[0], 0x00);
        let stmt_id = u32::from_le_bytes(ok[1..5].try_into().unwrap());
        let num_cols = u16::from_le_bytes(ok[5..7].try_into().unwrap());
        let num_params = u16::from_le_bytes(ok[7..9].try_into().unwrap());
        assert_eq!((num_cols, num_params), (1, 1));
        assert_signed_longlong_col(&pkts.packets[3], "v");
        stmt_id
    };

    // 2) COM_STMT_EXECUTE with signed int64 = 33
    packets.lock().unwrap().packets.clear();
    let mut exec_33 = vec![Command::StmtExecute as u8];
    exec_33.extend_from_slice(&stmt_id.to_le_bytes());
    exec_33.extend_from_slice(&[0, 1, 0, 0, 0]); // flags=0, iteration_count=1
    exec_33.push(0x00); // null_bitmap
    exec_33.push(0x01); // new_params_bound_flag
    exec_33.extend_from_slice(&[0x08, 0x00]); // MYSQL_TYPE_LONGLONG signed
    exec_33.extend_from_slice(&33i64.to_le_bytes());
    conn.dispatch(&exec_33).unwrap();
    {
        let pkts = packets.lock().unwrap();
        // col_count(1), col_def, EOF, binary_row, EOF
        assert_eq!(pkts.packets.len(), 5, "unexpected exec_33 packet count");
        assert_eq!(pkts.packets[0], vec![1]);
        assert_signed_longlong_col(&pkts.packets[1], "v");
        let mut expected_row = vec![0x00, 0x00];
        expected_row.extend_from_slice(&33i64.to_le_bytes());
        assert_eq!(pkts.packets[3], expected_row);
    }

    // 3) COM_STMT_EXECUTE with SQL NULL
    packets.lock().unwrap().packets.clear();
    let mut exec_null = vec![Command::StmtExecute as u8];
    exec_null.extend_from_slice(&stmt_id.to_le_bytes());
    exec_null.extend_from_slice(&[0, 1, 0, 0, 0]);
    exec_null.push(0x01); // null_bitmap: param 0 is NULL
    exec_null.push(0x01); // new_params_bound_flag
    exec_null.extend_from_slice(&[0x08, 0x00]); // MYSQL_TYPE_LONGLONG signed
    conn.dispatch(&exec_null).unwrap();
    {
        let pkts = packets.lock().unwrap();
        assert_eq!(pkts.packets.len(), 5, "unexpected exec_null packet count");
        assert_eq!(pkts.packets[0], vec![1]);
        assert_signed_longlong_col(&pkts.packets[1], "v");
        // Binary row: 0x00 header + null_bitmap with bit (0 + 2) = 0x04 set, no value bytes
        assert_eq!(pkts.packets[3], vec![0x00, 0x04]);
    }

    let mut close = vec![Command::StmtClose as u8];
    close.extend_from_slice(&stmt_id.to_le_bytes());
    conn.dispatch(&close).unwrap();
    conn.Close().unwrap();
    domain.close();
}
