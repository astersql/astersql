// Copyright 2026 AsterSQL.

use crate::pg_conn::PgService;
use crate::runtime::{BootstrapAuthMode, CanonicalConnectionDomain, ConcreteSessionDriver};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

fn read(socket: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0; 5];
    socket.read_exact(&mut header).unwrap();
    let length = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
    let mut body = vec![0; length - 4];
    socket.read_exact(&mut body).unwrap();
    (header[0], body)
}

fn send(socket: &mut TcpStream, tag: u8, body: &[u8]) {
    socket.write_all(&[tag]).unwrap();
    socket
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(body).unwrap();
}

fn connect(addr: std::net::SocketAddr) -> TcpStream {
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let startup = [196610u32.to_be_bytes().as_slice(), b"user\0root\0\0"].concat();
    socket
        .write_all(&((startup.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&startup).unwrap();
    while read(&mut socket).0 != b'Z' {}
    socket
}

fn query(socket: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
    send(socket, b'Q', &[sql.as_bytes(), b"\0"].concat());
    let mut messages = Vec::new();
    loop {
        let message = read(socket);
        let ready = message.0 == b'Z';
        messages.push(message);
        if ready {
            return messages;
        }
    }
}

fn error_state(body: &[u8]) -> Option<&str> {
    body.split(|byte| *byte == 0)
        .find_map(|field| field.strip_prefix(b"C"))
        .and_then(|state| std::str::from_utf8(state).ok())
}

fn row_count(messages: &[(u8, Vec<u8>)]) -> usize {
    messages.iter().filter(|message| message.0 == b'D').count()
}

fn parse(socket: &mut TcpStream, name: &str, sql: &str, oids: &[u32]) {
    let mut body = [name.as_bytes(), b"\0", sql.as_bytes(), b"\0"].concat();
    body.extend_from_slice(&(oids.len() as i16).to_be_bytes());
    for oid in oids {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    send(socket, b'P', &body);
}

fn bind_int(socket: &mut TcpStream, portal: &str, statement: &str, value: i32) {
    let bytes = value.to_string();
    let mut body = [portal.as_bytes(), b"\0", statement.as_bytes(), b"\0"].concat();
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
    body.extend_from_slice(bytes.as_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    send(socket, b'B', &body);
}

fn execute(socket: &mut TcpStream, portal: &str) {
    send(
        socket,
        b'E',
        &[portal.as_bytes(), b"\0", &0u32.to_be_bytes()].concat(),
    );
}

fn sync(socket: &mut TcpStream, status: u8) {
    send(socket, b'S', &[]);
    assert_eq!(read(socket), (b'Z', vec![status]));
}

fn start() -> (Arc<PgService>, std::net::SocketAddr) {
    let (service, addr, _) = start_with_domain();
    (service, addr)
}

fn start_with_domain() -> (
    Arc<PgService>,
    std::net::SocketAddr,
    Arc<astersql_domain::Domain>,
) {
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let service = PgService::start(
        listener,
        driver,
        Arc::new(CanonicalConnectionDomain::new(domain.clone())),
        false,
    )
    .unwrap();
    (service, addr, domain)
}

#[test]
fn failed_transaction_requires_rollback() {
    let (service, addr) = start();
    let mut socket = connect(addr);
    assert_eq!(
        query(
            &mut socket,
            "CREATE TABLE public.pg_tx_failed (id INT PRIMARY KEY)"
        )[0]
        .0,
        b'C'
    );
    assert_eq!(
        query(&mut socket, "BEGIN").last(),
        Some(&(b'Z', b"T".to_vec()))
    );
    assert_eq!(
        query(&mut socket, "INSERT INTO public.pg_tx_failed VALUES (1)")[0].0,
        b'C'
    );

    let failure = query(&mut socket, "INSERT INTO public.pg_tx_failed VALUES (1)");
    assert_eq!(failure[0].0, b'E');
    assert_eq!(failure.last(), Some(&(b'Z', b"E".to_vec())));

    let blocked = query(&mut socket, "SELECT 1");
    assert_eq!(blocked[0].0, b'E', "{blocked:?}");
    assert_eq!(error_state(&blocked[0].1), Some("25P02"));
    assert_eq!(blocked.last(), Some(&(b'Z', b"E".to_vec())));

    let committed = query(&mut socket, "COMMIT");
    assert_eq!(committed[0], (b'C', b"ROLLBACK\0".to_vec()));
    assert_eq!(committed.last(), Some(&(b'Z', b"I".to_vec())));
    assert_eq!(
        row_count(&query(&mut socket, "SELECT id FROM public.pg_tx_failed")),
        0
    );
    assert_eq!(
        query(&mut socket, "SELECT 1").last(),
        Some(&(b'Z', b"I".to_vec()))
    );

    assert_eq!(
        query(&mut socket, "BEGIN").last(),
        Some(&(b'Z', b"T".to_vec()))
    );
    let ddl = query(&mut socket, "CREATE TABLE public.pg_tx_ddl (id INT)");
    assert_eq!(error_state(&ddl[0].1), Some("0A000"));
    assert_eq!(ddl.last(), Some(&(b'Z', b"E".to_vec())));
    assert_eq!(
        query(&mut socket, "ROLLBACK").last(),
        Some(&(b'Z', b"I".to_vec()))
    );

    parse(
        &mut socket,
        "duplicate",
        "INSERT INTO public.pg_tx_failed VALUES ($1)",
        &[23],
    );
    assert_eq!(read(&mut socket), (b'1', vec![]));
    assert_eq!(
        query(&mut socket, "BEGIN").last(),
        Some(&(b'Z', b"T".to_vec()))
    );
    for portal in ["first", "duplicate"] {
        bind_int(&mut socket, portal, "duplicate", 2);
        assert_eq!(read(&mut socket), (b'2', vec![]));
        execute(&mut socket, portal);
        let response = read(&mut socket);
        if portal == "first" {
            assert_eq!(response, (b'C', b"INSERT 0 1\0".to_vec()));
            sync(&mut socket, b'T');
        } else {
            assert_eq!(response.0, b'E');
            assert_eq!(error_state(&response.1), Some("23505"));
            sync(&mut socket, b'E');
        }
    }
    parse(&mut socket, "blocked", "SELECT 1", &[]);
    let blocked = read(&mut socket);
    assert_eq!(blocked.0, b'E');
    assert_eq!(error_state(&blocked.1), Some("25P02"));
    sync(&mut socket, b'E');
    assert_eq!(
        query(&mut socket, "ROLLBACK").last(),
        Some(&(b'Z', b"I".to_vec()))
    );
    assert_eq!(
        row_count(&query(&mut socket, "SELECT id FROM public.pg_tx_failed")),
        0
    );
    send(&mut socket, b'X', &[]);
    service.close();
}

#[test]
fn prepared_dml_commit_and_rollback() {
    let (service, addr) = start();
    let mut writer = connect(addr);
    let mut observer = connect(addr);
    assert_eq!(
        query(
            &mut writer,
            "CREATE TABLE public.pg_tx_prepared (id INT PRIMARY KEY)"
        )[0]
        .0,
        b'C'
    );
    parse(
        &mut writer,
        "insert",
        "INSERT INTO public.pg_tx_prepared VALUES ($1)",
        &[23],
    );
    assert_eq!(read(&mut writer), (b'1', vec![]));

    assert_eq!(
        query(&mut writer, "BEGIN").last(),
        Some(&(b'Z', b"T".to_vec()))
    );
    bind_int(&mut writer, "p1", "insert", 1);
    assert_eq!(read(&mut writer), (b'2', vec![]));
    execute(&mut writer, "p1");
    assert_eq!(read(&mut writer), (b'C', b"INSERT 0 1\0".to_vec()));
    sync(&mut writer, b'T');
    assert_eq!(
        row_count(&query(
            &mut observer,
            "SELECT id FROM public.pg_tx_prepared"
        )),
        0
    );
    assert_eq!(
        query(&mut writer, "COMMIT").last(),
        Some(&(b'Z', b"I".to_vec()))
    );
    assert_eq!(
        row_count(&query(
            &mut observer,
            "SELECT id FROM public.pg_tx_prepared"
        )),
        1
    );

    assert_eq!(
        query(&mut writer, "BEGIN").last(),
        Some(&(b'Z', b"T".to_vec()))
    );
    bind_int(&mut writer, "p2", "insert", 2);
    assert_eq!(read(&mut writer), (b'2', vec![]));
    execute(&mut writer, "p2");
    assert_eq!(read(&mut writer), (b'C', b"INSERT 0 1\0".to_vec()));
    sync(&mut writer, b'T');
    assert_eq!(
        query(&mut writer, "ROLLBACK").last(),
        Some(&(b'Z', b"I".to_vec()))
    );
    assert_eq!(
        row_count(&query(
            &mut observer,
            "SELECT id FROM public.pg_tx_prepared"
        )),
        1
    );

    assert_eq!(
        query(&mut writer, "BEGIN").last(),
        Some(&(b'Z', b"T".to_vec()))
    );
    assert_eq!(
        query(&mut writer, "INSERT INTO public.pg_tx_prepared VALUES (3)")[0].0,
        b'C'
    );
    send(&mut writer, b'X', &[]);
    drop(writer);
    assert_eq!(
        row_count(&query(
            &mut observer,
            "SELECT id FROM public.pg_tx_prepared"
        )),
        1
    );
    send(&mut observer, b'X', &[]);
    service.close();
}

// Each extended statement gets a fresh unnamed statement/portal and a Sync.
fn path_request(socket: &mut TcpStream, sql: &str, extended: bool) -> Vec<(u8, Vec<u8>)> {
    if !extended {
        return query(socket, sql);
    }
    parse(socket, "", sql, &[]);
    send(socket, b'B', b"\0\0\0\0\0\0\0\0");
    send(socket, b'D', b"P\0");
    execute(socket, "");
    send(socket, b'S', &[]);
    let mut messages = Vec::new();
    loop {
        let message = read(socket);
        let ready = message.0 == b'Z';
        messages.push(message);
        if ready {
            return messages;
        }
    }
}

fn path_ok(socket: &mut TcpStream, sql: &str, extended: bool, status: u8) -> Vec<(u8, Vec<u8>)> {
    let messages = path_request(socket, sql, extended);
    assert!(!messages.iter().any(|m| m.0 == b'E'), "{sql}: {messages:?}");
    assert_eq!(messages.last(), Some(&(b'Z', vec![status])), "{sql}");
    assert!(messages.iter().any(|m| m.0 == b'C'), "{sql}");
    messages
}

fn path_rows(messages: &[(u8, Vec<u8>)]) -> Vec<Vec<Option<String>>> {
    messages
        .iter()
        .filter(|m| m.0 == b'D')
        .map(|m| {
            let count = i16::from_be_bytes(m.1[..2].try_into().unwrap());
            let mut offset = 2;
            (0..count)
                .map(|_| {
                    let length = i32::from_be_bytes(m.1[offset..offset + 4].try_into().unwrap());
                    offset += 4;
                    if length == -1 {
                        return None;
                    }
                    let value =
                        String::from_utf8(m.1[offset..offset + length as usize].to_vec()).unwrap();
                    offset += length as usize;
                    Some(value)
                })
                .collect()
        })
        .collect()
}

fn path_value(socket: &mut TcpStream, extended: bool, status: u8, expected: &str) {
    let messages = path_ok(socket, "SHOW search_path", extended, status);
    assert_eq!(path_rows(&messages), vec![vec![Some(expected.into())]]);
    let description = &messages.iter().find(|m| m.0 == b'T').unwrap().1;
    assert!(description.starts_with(b"\0\x01search_path\0"));
    let field = &description[14..];
    assert_eq!(u32::from_be_bytes(field[6..10].try_into().unwrap()), 25);
    assert_eq!(i16::from_be_bytes(field[10..12].try_into().unwrap()), -1);
    assert_eq!(i32::from_be_bytes(field[12..16].try_into().unwrap()), -1);
    assert_eq!(i16::from_be_bytes(field[16..18].try_into().unwrap()), 0);
}

#[test]
fn pg11_04() {
    for extended in [false, true] {
        let (service, addr) = start();
        let mut a = connect(addr);
        let mut b = connect(addr);
        path_value(&mut a, extended, b'I', "public");
        path_value(&mut b, extended, b'I', "public");
        path_ok(
            &mut a,
            "CREATE TABLE public.path_doc (id integer PRIMARY KEY, v integer)",
            extended,
            b'I',
        );
        path_ok(
            &mut a,
            "INSERT INTO public.path_doc VALUES (1,10)",
            extended,
            b'I',
        );
        // SET and RESET each commit or roll back from an independent initial value.
        for reset in [false, true] {
            for commit in [true, false] {
                let before = if reset { "pg_catalog" } else { "public" };
                let during = if reset { "public" } else { "pg_catalog" };
                path_ok(
                    &mut a,
                    &format!("SET search_path TO {before}"),
                    extended,
                    b'I',
                );
                path_ok(&mut a, "BEGIN", extended, b'T');
                path_ok(
                    &mut a,
                    if reset {
                        "RESET search_path"
                    } else {
                        "SET search_path TO pg_catalog"
                    },
                    extended,
                    b'T',
                );
                path_value(&mut a, extended, b'T', during);
                path_ok(
                    &mut a,
                    "INSERT INTO public.path_doc VALUES (2,20)",
                    extended,
                    b'T',
                );
                let rows = path_ok(
                    &mut a,
                    "SELECT id,v FROM public.path_doc ORDER BY id",
                    extended,
                    b'T',
                );
                assert_eq!(
                    path_rows(&rows),
                    vec![
                        vec![Some("1".into()), Some("10".into())],
                        vec![Some("2".into()), Some("20".into())]
                    ]
                );
                path_value(&mut b, extended, b'I', "public");
                assert_eq!(
                    row_count(&path_ok(&mut b, "SELECT id FROM path_doc", extended, b'I')),
                    1
                );
                path_ok(
                    &mut a,
                    if commit { "COMMIT" } else { "ROLLBACK" },
                    extended,
                    b'I',
                );
                path_value(&mut a, extended, b'I', if commit { during } else { before });
                let rows = path_ok(
                    &mut b,
                    "SELECT id,v FROM path_doc ORDER BY id",
                    extended,
                    b'I',
                );
                let mut expected = vec![vec![Some("1".into()), Some("10".into())]];
                if commit {
                    expected.push(vec![Some("2".into()), Some("20".into())]);
                }
                assert_eq!(path_rows(&rows), expected);
                if (if commit { during } else { before }) == "public" {
                    assert_eq!(
                        path_rows(&path_ok(
                            &mut a,
                            "SELECT id,v FROM path_doc ORDER BY id",
                            extended,
                            b'I'
                        )),
                        expected
                    );
                }
                path_value(&mut b, extended, b'I', "public");
                if commit {
                    path_ok(
                        &mut a,
                        "DELETE FROM public.path_doc WHERE id=2",
                        extended,
                        b'I',
                    );
                }
            }
        }
        // Empty effective path is NULL, while SHOW preserves the setting; rollback restores it.
        path_ok(&mut a, "SET search_path TO public", extended, b'I');
        path_ok(&mut a, "BEGIN", extended, b'T');
        path_ok(&mut a, "SET search_path TO ''", extended, b'T');
        path_value(&mut a, extended, b'T', "\"\"");
        assert_eq!(
            path_rows(&path_ok(&mut a, "SELECT current_schema()", extended, b'T')),
            vec![vec![None]]
        );
        path_ok(&mut a, "ROLLBACK", extended, b'I');
        path_value(&mut a, extended, b'I', "public");
        // Syntax error aborts the real transaction; Sync alone must not restore it.
        path_ok(&mut a, "BEGIN", extended, b'T');
        path_ok(&mut a, "SET search_path TO pg_catalog", extended, b'T');
        path_ok(
            &mut a,
            "INSERT INTO public.path_doc VALUES (3,30)",
            extended,
            b'T',
        );
        let failure = path_request(&mut a, "SET search_path TO", extended);
        assert_eq!(
            error_state(&failure.iter().find(|m| m.0 == b'E').unwrap().1),
            Some("42601")
        );
        assert_eq!(failure.last(), Some(&(b'Z', b"E".to_vec())));
        for sql in [
            "SHOW search_path",
            "SET search_path TO public",
            "RESET search_path",
        ] {
            let failure = path_request(&mut a, sql, extended);
            assert_eq!(
                error_state(&failure.iter().find(|m| m.0 == b'E').unwrap().1),
                Some("25P02")
            );
            assert_eq!(failure.last(), Some(&(b'Z', b"E".to_vec())));
        }
        path_value(&mut b, extended, b'I', "public");
        path_ok(&mut a, "ROLLBACK", extended, b'I');
        path_value(&mut a, extended, b'I', "public");
        assert_eq!(
            path_rows(&path_ok(
                &mut a,
                "SELECT id,v FROM path_doc",
                extended,
                b'I'
            )),
            vec![vec![Some("1".into()), Some("10".into())]]
        );
        path_ok(&mut a, "RESET search_path", extended, b'I');
        path_ok(&mut a, "DROP TABLE public.path_doc", extended, b'I');
        send(&mut a, b'X', &[]);
        send(&mut b, b'X', &[]);
        service.close();
        assert!(TcpStream::connect(addr).is_err());
        eprintln!(
            "pg11_04 extended={extended}: 4 SET/RESET end variants, empty/NULL rollback, failed recovery, cleanup passed"
        );
    }
}

#[test]
fn pg11_05() {
    for extended in [false, true] {
        let (service, addr) = start();
        let mut a = connect(addr);
        let mut b = connect(addr);
        path_ok(
            &mut a,
            "CREATE TABLE public.pg1105_doc (id integer PRIMARY KEY, v integer)",
            extended,
            b'I',
        );
        path_ok(
            &mut a,
            "INSERT INTO public.pg1105_doc VALUES (1,10)",
            extended,
            b'I',
        );
        let notice = path_ok(
            &mut a,
            "SET LOCAL search_path TO pg_catalog",
            extended,
            b'I',
        );
        assert!(
            notice
                .iter()
                .any(|m| m.0 == b'N' && error_state(&m.1) == Some("25P01"))
        );
        path_value(&mut a, extended, b'I', "public");
        // Each sequence starts from a fresh session value; ordinary SET/RESET
        // override preceding LOCAL, but LOCAL never replaces the commit value.
        for (commands, during, committed) in [
            (
                vec!["SET LOCAL search_path TO pg_catalog"],
                "pg_catalog",
                "public",
            ),
            (
                vec![
                    "SET search_path TO pg_catalog",
                    "SET LOCAL search_path TO public",
                ],
                "public",
                "pg_catalog",
            ),
            (
                vec!["SET LOCAL search_path TO pg_catalog", "RESET search_path"],
                "public",
                "public",
            ),
            (
                vec![
                    "SET search_path TO pg_catalog",
                    "SET LOCAL search_path TO public",
                    "SET search_path TO pg_catalog",
                ],
                "pg_catalog",
                "pg_catalog",
            ),
            (
                vec![
                    "SET search_path TO pg_catalog",
                    "SET LOCAL search_path TO DEFAULT",
                ],
                "public",
                "pg_catalog",
            ),
            (vec!["SET LOCAL search_path TO ''"], "\"\"", "public"),
            (
                vec![
                    "SET search_path TO pg_catalog",
                    "RESET search_path",
                    "SET LOCAL search_path TO pg_catalog",
                ],
                "pg_catalog",
                "public",
            ),
        ] {
            for commit in [true, false] {
                path_ok(&mut a, "SET search_path TO public", extended, b'I');
                path_ok(&mut a, "BEGIN", extended, b'T');
                for sql in &commands {
                    path_ok(&mut a, sql, extended, b'T');
                }
                path_value(&mut a, extended, b'T', during);
                path_ok(
                    &mut a,
                    "INSERT INTO public.pg1105_doc VALUES (2,20)",
                    extended,
                    b'T',
                );
                assert_eq!(
                    row_count(&path_ok(
                        &mut b,
                        "SELECT id FROM pg1105_doc",
                        extended,
                        b'I'
                    )),
                    1
                );
                if during == "\"\"" {
                    assert_eq!(
                        path_rows(&path_ok(&mut a, "SELECT current_schema()", extended, b'T')),
                        vec![vec![None]]
                    );
                }
                path_value(&mut b, extended, b'I', "public");
                path_ok(
                    &mut a,
                    if commit { "COMMIT" } else { "ROLLBACK" },
                    extended,
                    b'I',
                );
                path_value(
                    &mut a,
                    extended,
                    b'I',
                    if commit { committed } else { "public" },
                );
                let expected = if commit {
                    vec![
                        vec![Some("1".into()), Some("10".into())],
                        vec![Some("2".into()), Some("20".into())],
                    ]
                } else {
                    vec![vec![Some("1".into()), Some("10".into())]]
                };
                assert_eq!(
                    path_rows(&path_ok(
                        &mut b,
                        "SELECT id,v FROM pg1105_doc ORDER BY id",
                        extended,
                        b'I'
                    )),
                    expected
                );
                if (if commit { committed } else { "public" }) == "public" {
                    assert_eq!(
                        path_rows(&path_ok(
                            &mut a,
                            "SELECT id,v FROM pg1105_doc ORDER BY id",
                            extended,
                            b'I'
                        )),
                        expected
                    );
                }
                if commit {
                    path_ok(
                        &mut a,
                        "DELETE FROM public.pg1105_doc WHERE id=2",
                        extended,
                        b'I',
                    );
                }
            }
        }
        path_ok(&mut a, "SET search_path TO public", extended, b'I');
        path_ok(&mut a, "BEGIN", extended, b'T');
        path_ok(
            &mut a,
            "SET LOCAL search_path TO pg_catalog",
            extended,
            b'T',
        );
        path_ok(
            &mut a,
            "INSERT INTO public.pg1105_doc VALUES (3,30)",
            extended,
            b'T',
        );
        for (sql, expected) in [
            ("SET LOCAL search_path TO NULL", "42601"),
            ("SET LOCAL search_path TO public", "25P02"),
        ] {
            let failure = path_request(&mut a, sql, extended);
            assert_eq!(
                error_state(&failure.iter().find(|m| m.0 == b'E').unwrap().1),
                Some(expected)
            );
            assert_eq!(failure.last(), Some(&(b'Z', b"E".to_vec())));
        }
        path_ok(&mut a, "ROLLBACK", extended, b'I');
        path_value(&mut a, extended, b'I', "public");
        path_value(&mut b, extended, b'I', "public");
        path_ok(&mut a, "RESET search_path", extended, b'I');
        assert_eq!(
            path_rows(&path_ok(
                &mut a,
                "SELECT id,v FROM pg1105_doc ORDER BY id",
                extended,
                b'I'
            )),
            vec![vec![Some("1".into()), Some("10".into())]]
        );
        path_ok(&mut a, "DROP TABLE public.pg1105_doc", extended, b'I');
        send(&mut a, b'X', &[]);
        send(&mut b, b'X', &[]);
        service.close();
        assert!(TcpStream::connect(addr).is_err());
        eprintln!(
            "pg11_05 extended={extended}: outside notice, 14 lifecycle variants, NULL/error recovery and cleanup passed"
        );
    }
}

#[test]
fn pg11_06() {
    for extended in [false, true] {
        let (service, addr) = start();
        let mut a = connect(addr);
        let mut b = connect(addr);
        path_ok(
            &mut a,
            "CREATE TABLE public.pg1106_doc (id integer PRIMARY KEY, v integer)",
            extended,
            b'I',
        );
        path_ok(
            &mut a,
            "INSERT INTO public.pg1106_doc VALUES (1,10)",
            extended,
            b'I',
        );
        let baseline = vec![vec![Some("1".into()), Some("10".into())]];
        for setting in [
            "SET search_path TO pg_catalog",
            "SET search_path TO ''",
            "SET LOCAL search_path TO pg_catalog",
        ] {
            path_value(&mut a, extended, b'I', "public");
            path_ok(&mut a, "BEGIN", extended, b'T');
            path_ok(&mut a, setting, extended, b'T');
            let empty = setting == "SET search_path TO ''";
            path_value(
                &mut a,
                extended,
                b'T',
                if empty { "\"\"" } else { "pg_catalog" },
            );
            if empty {
                assert_eq!(
                    path_rows(&path_ok(&mut a, "SELECT current_schema()", extended, b'T')),
                    vec![vec![None]]
                );
            }
            path_ok(
                &mut a,
                "UPDATE public.pg1106_doc SET v=11 WHERE id=1",
                extended,
                b'T',
            );
            let failure = path_request(
                &mut a,
                "INSERT INTO public.pg1106_doc VALUES (1,99)",
                extended,
            );
            assert_eq!(
                error_state(&failure.iter().find(|m| m.0 == b'E').unwrap().1),
                Some("23505")
            );
            assert_eq!(failure.last(), Some(&(b'Z', b"E".to_vec())));
            for sql in [
                "SHOW search_path",
                "SET search_path TO public",
                "RESET search_path",
                "SET LOCAL search_path TO public",
                "SET search_path TO DEFAULT",
                "SET LOCAL search_path TO ''",
                "SELECT current_schema()",
                "SHOW search_path",
            ] {
                let blocked = path_request(&mut a, sql, extended);
                assert_eq!(
                    error_state(&blocked.iter().find(|m| m.0 == b'E').unwrap().1),
                    Some("25P02"),
                    "{sql}: {blocked:?}"
                );
                assert_eq!(blocked.last(), Some(&(b'Z', b"E".to_vec())));
                assert!(!blocked.iter().any(|m| matches!(m.0, b'C' | b'D' | b'N')));
                if extended {
                    assert_eq!(blocked.first().unwrap().0, b'E');
                    sync(&mut a, b'E');
                }
                path_value(&mut b, extended, b'I', "public");
                assert_eq!(
                    path_rows(&path_ok(
                        &mut b,
                        "SELECT id,v FROM pg1106_doc ORDER BY id",
                        extended,
                        b'I'
                    )),
                    baseline
                );
            }
            path_ok(&mut a, "ROLLBACK", extended, b'I');
            path_value(&mut a, extended, b'I', "public");
            assert_eq!(
                path_rows(&path_ok(
                    &mut a,
                    "SELECT id,v FROM pg1106_doc ORDER BY id",
                    extended,
                    b'I'
                )),
                baseline
            );
        }
        // NULL is invalid input, not a successful NULL setting.
        path_ok(&mut a, "BEGIN", extended, b'T');
        let invalid = path_request(&mut a, "SET LOCAL search_path TO NULL", extended);
        assert_eq!(
            error_state(&invalid.iter().find(|m| m.0 == b'E').unwrap().1),
            Some("42601")
        );
        assert_eq!(invalid.last(), Some(&(b'Z', b"E".to_vec())));
        path_ok(&mut a, "ROLLBACK", extended, b'I');
        path_value(&mut a, extended, b'I', "public");
        path_ok(&mut a, "RESET search_path", extended, b'I');
        path_ok(&mut a, "DROP TABLE public.pg1106_doc", extended, b'I');
        send(&mut a, b'X', &[]);
        send(&mut b, b'X', &[]);
        service.close();
        assert!(TcpStream::connect(addr).is_err());
        eprintln!(
            "pg11_06 extended={extended}: 3 duplicate-key recovery variants, 24 blocked requests, NULL recovery and cleanup passed"
        );
    }
}

#[test]
fn pg11_17() {
    fn run(socket: &mut TcpStream, sql: &str, extended: bool) -> Vec<(u8, Vec<u8>)> {
        if !extended {
            return query(socket, sql);
        }
        parse(socket, "", sql, &[]);
        assert_eq!(read(socket), (b'1', vec![]), "{sql}");
        send(socket, b'D', b"S\0");
        assert_eq!(read(socket), (b't', 0i16.to_be_bytes().to_vec()));
        let description = read(socket);
        if sql.starts_with("SELECT") {
            assert_eq!(description.0, b'T', "{sql}");
            if sql.contains("val(") {
                let field = &description.1;
                assert_eq!(&field[..4], b"\0\x01v\0");
                assert_eq!(&field[10..14], &20u32.to_be_bytes());
                assert_eq!(&field[14..16], &8i16.to_be_bytes());
            }
        } else {
            assert_eq!(description, (b'n', vec![]));
        }
        let mut body = b"\0\0".to_vec();
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        send(socket, b'B', &body);
        assert_eq!(read(socket), (b'2', vec![]), "{sql}");
        execute(socket, "");
        send(socket, b'S', &[]);
        let mut messages = Vec::new();
        loop {
            let m = read(socket);
            let done = m.0 == b'Z';
            messages.push(m);
            if done {
                return messages;
            }
        }
    }
    fn ok(socket: &mut TcpStream, sql: &str, extended: bool, status: u8) -> Vec<(u8, Vec<u8>)> {
        let m = run(socket, sql, extended);
        assert!(!m.iter().any(|m| m.0 == b'E'), "{sql}: {m:?}");
        assert_eq!(m.last(), Some(&(b'Z', vec![status])), "{sql}");
        m
    }
    fn value(socket: &mut TcpStream, sql: &str, expected: Option<i64>, extended: bool, status: u8) {
        let m = ok(socket, sql, extended, status);
        let rows: Vec<_> = m.iter().filter(|m| m.0 == b'D').collect();
        assert_eq!(rows.len(), 1, "{sql}");
        let data = &rows[0].1;
        assert_eq!(&data[..2], &1i16.to_be_bytes());
        match expected {
            Some(v) => {
                let text = v.to_string();
                assert_eq!(&data[2..6], &(text.len() as i32).to_be_bytes());
                assert_eq!(&data[6..], text.as_bytes(), "{sql}");
            }
            None => assert_eq!(&data[2..], &(-1i32).to_be_bytes()),
        }
    }
    for extended in [false, true] {
        for scenario in 0..4 {
            let (service, addr) = start();
            let mut a = connect(addr);
            let mut b = connect(addr);
            ok(
                &mut a,
                "CREATE SEQUENCE public.seq_contract AS bigint INCREMENT BY 1 MINVALUE 1 MAXVALUE 1000 START WITH 10 CACHE 1 NO CYCLE",
                false,
                b'I',
            );
            ok(
                &mut a,
                "CREATE TABLE public.seq_rows (id integer PRIMARY KEY,v bigint)",
                false,
                b'I',
            );
            if scenario == 1 {
                value(
                    &mut a,
                    "SELECT nextval('public.seq_contract'::regclass) AS v",
                    Some(10),
                    extended,
                    b'I',
                );
            }
            ok(&mut a, "BEGIN", extended, b'T');
            if scenario == 1 {
                value(
                    &mut a,
                    "SELECT setval('public.seq_contract'::regclass,80,true) AS v",
                    Some(80),
                    extended,
                    b'T',
                );
                value(
                    &mut b,
                    "SELECT nextval('public.seq_contract'::regclass) AS v",
                    Some(81),
                    extended,
                    b'I',
                );
            } else {
                value(
                    &mut a,
                    "SELECT nextval('public.seq_contract'::regclass) AS v",
                    Some(10),
                    extended,
                    b'T',
                );
                ok(
                    &mut a,
                    "INSERT INTO public.seq_rows VALUES (1,10)",
                    extended,
                    b'T',
                );
                assert_eq!(
                    row_count(&ok(
                        &mut b,
                        "SELECT id,v FROM public.seq_rows ORDER BY id",
                        extended,
                        b'I'
                    )),
                    0
                );
            }
            if scenario == 2 {
                value(
                    &mut a,
                    "SELECT setval('public.seq_contract'::regclass,NULL,true) AS v",
                    None,
                    extended,
                    b'T',
                );
                let m = run(
                    &mut a,
                    "SELECT setval('public.seq_contract'::regclass,0,true) AS v",
                    extended,
                );
                let error = m.iter().find(|m| m.0 == b'E').unwrap();
                assert_eq!(error_state(&error.1), Some("22003"));
                assert_eq!(m.last(), Some(&(b'Z', vec![b'E'])));
                let blocked = query(&mut a, "SELECT 1");
                assert_eq!(error_state(&blocked[0].1), Some("25P02"));
                if extended {
                    sync(&mut a, b'E');
                }
            }
            if scenario == 3 {
                send(&mut a, b'X', &[]);
                drop(a);
                // A new connection has no currval; close must roll back its rows.
                a = connect(addr);
            } else {
                ok(&mut a, "ROLLBACK", extended, b'I');
            }
            if scenario != 3 {
                value(
                    &mut a,
                    "SELECT currval('public.seq_contract'::regclass) AS v",
                    Some(if scenario == 1 { 80 } else { 10 }),
                    extended,
                    b'I',
                );
            } else {
                let m = run(
                    &mut a,
                    "SELECT currval('public.seq_contract'::regclass) AS v",
                    extended,
                );
                assert_eq!(
                    error_state(&m.iter().find(|m| m.0 == b'E').unwrap().1),
                    Some("55000")
                );
                assert_eq!(m.last(), Some(&(b'Z', vec![b'I'])));
            }
            assert_eq!(
                row_count(&ok(
                    &mut b,
                    "SELECT id,v FROM public.seq_rows ORDER BY id",
                    extended,
                    b'I'
                )),
                0
            );
            value(
                &mut b,
                "SELECT nextval('public.seq_contract'::regclass) AS v",
                Some(if scenario == 1 { 82 } else { 11 }),
                extended,
                b'I',
            );
            value(&mut a, "SELECT 1 AS ok", Some(1), extended, b'I');
            value(&mut b, "SELECT 1 AS ok", Some(1), extended, b'I');
            ok(&mut a, "DROP TABLE public.seq_rows", false, b'I');
            ok(&mut a, "DROP SEQUENCE public.seq_contract", false, b'I');
            send(&mut a, b'X', &[]);
            send(&mut b, b'X', &[]);
            service.close();
            assert!(TcpStream::connect(addr).is_err());
            eprintln!("pg11_17 extended={extended} scenario={scenario} passed");
        }
    }
}

#[test]
fn pg11_27() {
    fn run(socket: &mut TcpStream, sql: &str, extended: bool) -> Vec<(u8, Vec<u8>)> {
        if !extended {
            return query(socket, sql);
        }
        parse(socket, "", sql, &[]);
        assert_eq!(read(socket), (b'1', vec![]), "{sql}");
        send(socket, b'D', b"S\0");
        assert_eq!(read(socket), (b't', 0i16.to_be_bytes().to_vec()));
        let description = read(socket);
        if sql.starts_with("SELECT") {
            assert_eq!(description.0, b'T', "{sql}");
            if sql.contains("val(") {
                let field = &description.1;
                assert_eq!(&field[..4], b"\0\x01v\0");
                assert_eq!(&field[10..14], &20u32.to_be_bytes());
                assert_eq!(&field[14..16], &8i16.to_be_bytes());
            }
        } else {
            assert_eq!(description, (b'n', vec![]));
        }
        let mut body = b"\0\0".to_vec();
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        send(socket, b'B', &body);
        assert_eq!(read(socket), (b'2', vec![]), "{sql}");
        execute(socket, "");
        send(socket, b'S', &[]);
        let mut messages = Vec::new();
        loop {
            let m = read(socket);
            let done = m.0 == b'Z';
            messages.push(m);
            if done {
                return messages;
            }
        }
    }
    fn ok(socket: &mut TcpStream, sql: &str, extended: bool, status: u8) -> Vec<(u8, Vec<u8>)> {
        let m = run(socket, sql, extended);
        assert!(!m.iter().any(|m| m.0 == b'E'), "{sql}: {m:?}");
        assert_eq!(m.last(), Some(&(b'Z', vec![status])), "{sql}");
        m
    }
    fn value(socket: &mut TcpStream, sql: &str, expected: Option<i64>, extended: bool, status: u8) {
        let m = ok(socket, sql, extended, status);
        let rows: Vec<_> = m.iter().filter(|m| m.0 == b'D').collect();
        assert_eq!(rows.len(), 1, "{sql}");
        let data = &rows[0].1;
        assert_eq!(&data[..2], &1i16.to_be_bytes());
        match expected {
            Some(v) => {
                let text = v.to_string();
                assert_eq!(&data[2..6], &(text.len() as i32).to_be_bytes());
                assert_eq!(&data[6..], text.as_bytes(), "{sql}");
            }
            None => assert_eq!(&data[2..], &(-1i32).to_be_bytes()),
        }
    }
    for extended in [false, true] {
        for scenario in 0..3 {
            let (service, addr) = start();
            let mut a = connect(addr);
            let mut b = connect(addr);
            ok(
                &mut a,
                "CREATE TABLE public.identity_rollback (id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10 MINVALUE 1 MAXVALUE 1000 CACHE 1) PRIMARY KEY,note text)",
                false,
                b'I',
            );
            // Resolve the owned sequence from metadata, never from its generated name.
            let m = ok(
                &mut a,
                "SELECT relname FROM pg_catalog.pg_class WHERE relkind = 'S'",
                false,
                b'I',
            );
            let row = &m.iter().find(|m| m.0 == b'D').unwrap().1;
            assert_eq!(row_count(&m), 1);
            let seq = std::str::from_utf8(&row[6..]).unwrap();
            let curr = format!("SELECT currval('{seq}'::regclass) AS v");
            let m = run(&mut b, &curr, extended);
            assert_eq!(
                error_state(&m.iter().find(|m| m.0 == b'E').unwrap().1),
                Some("55000")
            );
            assert_eq!(m.last(), Some(&(b'Z', vec![b'I'])));
            ok(&mut a, "BEGIN", extended, b'T');
            ok(
                &mut a,
                "INSERT INTO public.identity_rollback(note) VALUES (NULL)",
                extended,
                b'T',
            );
            value(
                &mut a,
                "SELECT id AS v FROM public.identity_rollback",
                Some(10),
                extended,
                b'T',
            );
            value(
                &mut a,
                "SELECT note AS v FROM public.identity_rollback",
                None,
                extended,
                b'T',
            );
            assert_eq!(
                row_count(&ok(
                    &mut b,
                    "SELECT id FROM public.identity_rollback",
                    extended,
                    b'I'
                )),
                0
            );
            value(&mut a, &curr, Some(10), extended, b'T');
            if scenario == 1 {
                let m = run(
                    &mut a,
                    "INSERT INTO public.identity_rollback(id) OVERRIDING SYSTEM VALUE VALUES (NULL)",
                    extended,
                );
                assert_eq!(
                    error_state(&m.iter().find(|m| m.0 == b'E').unwrap().1),
                    Some("23502")
                );
                assert_eq!(row_count(&m), 0);
                assert_eq!(m.last(), Some(&(b'Z', vec![b'E'])));
                let blocked = query(&mut a, "SELECT 1");
                assert_eq!(
                    error_state(&blocked.iter().find(|m| m.0 == b'E').unwrap().1),
                    Some("25P02")
                );
                if extended {
                    sync(&mut a, b'E');
                }
            }
            if scenario == 2 {
                send(&mut a, b'X', &[]);
                drop(a);
                a = connect(addr);
                let m = run(&mut a, &curr, extended);
                assert_eq!(
                    error_state(&m.iter().find(|m| m.0 == b'E').unwrap().1),
                    Some("55000")
                );
            } else {
                ok(&mut a, "ROLLBACK", extended, b'I');
                value(&mut a, &curr, Some(10), extended, b'I');
            }
            for socket in [&mut a, &mut b] {
                assert_eq!(
                    row_count(&ok(
                        socket,
                        "SELECT id,note FROM public.identity_rollback",
                        extended,
                        b'I'
                    )),
                    0
                );
            }
            ok(
                &mut b,
                "INSERT INTO public.identity_rollback(note) VALUES ('survivor')",
                extended,
                b'I',
            );
            value(
                &mut b,
                "SELECT id AS v FROM public.identity_rollback",
                Some(11),
                extended,
                b'I',
            );
            value(&mut b, &curr, Some(11), extended, b'I');
            if scenario != 2 {
                value(&mut a, &curr, Some(10), extended, b'I');
            }
            send(&mut a, b'X', &[]);
            drop(a);
            // Closing A cannot clear B's private currval or its committed row.
            let committed = ok(
                &mut b,
                "SELECT id,note FROM public.identity_rollback",
                extended,
                b'I',
            );
            let rows: Vec<_> = committed
                .iter()
                .filter(|m| m.0 == b'D')
                .map(|m| m.1.as_slice())
                .collect();
            let expected = [
                2i16.to_be_bytes().as_slice(),
                2i32.to_be_bytes().as_slice(),
                b"11",
                8i32.to_be_bytes().as_slice(),
                b"survivor",
            ]
            .concat();
            assert_eq!(rows, vec![expected.as_slice()]);
            value(&mut b, &curr, Some(11), extended, b'I');
            value(
                &mut b,
                "SELECT id AS v FROM public.identity_rollback",
                Some(11),
                extended,
                b'I',
            );
            value(&mut b, "SELECT 1 AS ok", Some(1), extended, b'I');
            ok(&mut b, "DROP TABLE public.identity_rollback", false, b'I');
            send(&mut b, b'X', &[]);
            service.close();
            assert!(TcpStream::connect(addr).is_err());
            eprintln!("pg11_27 extended={extended} scenario={scenario} passed");
        }
    }
}

#[test]
fn pg11_28() {
    fn run(socket: &mut TcpStream, sql: &str, extended: bool) -> Vec<(u8, Vec<u8>)> {
        if !extended {
            return query(socket, sql);
        }
        parse(socket, "", sql, &[]);
        assert_eq!(read(socket), (b'1', vec![]), "{sql}");
        send(socket, b'D', b"S\0");
        assert_eq!(read(socket), (b't', 0i16.to_be_bytes().to_vec()));
        let description = read(socket);
        if sql.starts_with("SELECT") || sql.contains("RETURNING") {
            assert_eq!(description.0, b'T', "{sql}");
            if sql.contains("val(") {
                let field = &description.1;
                assert_eq!(&field[..4], b"\0\x01v\0");
                assert_eq!(&field[10..14], &20u32.to_be_bytes());
                assert_eq!(&field[14..16], &8i16.to_be_bytes());
            }
        } else {
            assert_eq!(description, (b'n', vec![]));
        }
        let mut body = b"\0\0".to_vec();
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        send(socket, b'B', &body);
        assert_eq!(read(socket), (b'2', vec![]), "{sql}");
        execute(socket, "");
        send(socket, b'S', &[]);
        let mut messages = Vec::new();
        loop {
            let m = read(socket);
            let done = m.0 == b'Z';
            messages.push(m);
            if done {
                return messages;
            }
        }
    }
    fn ok(socket: &mut TcpStream, sql: &str, extended: bool, status: u8) -> Vec<(u8, Vec<u8>)> {
        let m = run(socket, sql, extended);
        assert!(!m.iter().any(|m| m.0 == b'E'), "{sql}: {m:?}");
        assert_eq!(m.last(), Some(&(b'Z', vec![status])), "{sql}");
        m
    }
    fn value(socket: &mut TcpStream, sql: &str, expected: Option<i64>, extended: bool, status: u8) {
        let m = ok(socket, sql, extended, status);
        let rows: Vec<_> = m.iter().filter(|m| m.0 == b'D').collect();
        assert_eq!(rows.len(), 1, "{sql}");
        let data = &rows[0].1;
        assert_eq!(&data[..2], &1i16.to_be_bytes());
        match expected {
            Some(v) => {
                let text = v.to_string();
                assert_eq!(&data[2..6], &(text.len() as i32).to_be_bytes());
                assert_eq!(&data[6..], text.as_bytes(), "{sql}");
            }
            None => assert_eq!(&data[2..], &(-1i32).to_be_bytes()),
        }
    }

    fn rows(m: &[(u8, Vec<u8>)]) -> Vec<Vec<u8>> {
        m.iter()
            .filter(|m| m.0 == b'D')
            .map(|m| m.1.clone())
            .collect()
    }
    fn row(id: &str, note: Option<&str>) -> Vec<u8> {
        let mut b = 2i16.to_be_bytes().to_vec();
        for v in [Some(id), note] {
            if let Some(v) = v {
                b.extend_from_slice(&(v.len() as i32).to_be_bytes());
                b.extend_from_slice(v.as_bytes());
            } else {
                b.extend_from_slice(&(-1i32).to_be_bytes());
            }
        }
        b
    }
    for extended in [false, true] {
        for transaction in [false, true] {
            let (service, addr) = start();
            let mut a = connect(addr);
            let mut b = connect(addr);
            ok(
                &mut a,
                "CREATE TABLE public.identity_failure (id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10 MINVALUE 1 MAXVALUE 1000 CACHE 1) PRIMARY KEY,note text UNIQUE)",
                false,
                b'I',
            );
            let seed = ok(
                &mut a,
                "INSERT INTO public.identity_failure(note) VALUES ('seed') RETURNING id,note",
                extended,
                b'I',
            );
            assert_eq!(rows(&seed), vec![row("10", Some("seed"))]);
            if transaction {
                ok(&mut a, "BEGIN", extended, b'T');
            }
            let failed = run(
                &mut a,
                "INSERT INTO public.identity_failure(note) VALUES ('seed') RETURNING id,note",
                extended,
            );
            assert_eq!(
                error_state(
                    &failed
                        .iter()
                        .find(|m| m.0 == b'E')
                        .expect("unique violation")
                        .1
                ),
                Some("23505")
            );
            assert!(rows(&failed).is_empty());
            assert!(!failed.iter().any(|m| m.0 == b'C'));
            assert_eq!(
                failed.last(),
                Some(&(b'Z', vec![if transaction { b'E' } else { b'I' }]))
            );
            if transaction {
                let blocked = query(&mut a, "SELECT 1");
                assert_eq!(
                    error_state(&blocked.iter().find(|m| m.0 == b'E').unwrap().1),
                    Some("25P02")
                );
                assert_eq!(blocked.last(), Some(&(b'Z', vec![b'E'])));
                if extended {
                    sync(&mut a, b'E');
                }
                ok(&mut a, "ROLLBACK", extended, b'I');
            }
            value(&mut a, "SELECT 1 AS ok", Some(1), extended, b'I');
            let snapshot = "SELECT id,note FROM public.identity_failure ORDER BY id";
            assert_eq!(
                rows(&ok(&mut b, snapshot, extended, b'I')),
                vec![row("10", Some("seed"))]
            );
            let after = ok(
                &mut a,
                "INSERT INTO public.identity_failure(note) VALUES ('after') RETURNING id,note",
                extended,
                b'I',
            );
            assert_eq!(
                rows(&after),
                vec![row("12", Some("after"))],
                "allocated 11 must not be reclaimed"
            );
            assert_eq!(
                rows(&ok(&mut b, snapshot, extended, b'I')),
                vec![row("10", Some("seed")), row("12", Some("after"))]
            );
            // Independent UNIQUE permits multiple SQL NULLs; both consume real identities.
            for id in ["13", "14"] {
                assert_eq!(
                    rows(&ok(
                        &mut a,
                        "INSERT INTO public.identity_failure(note) VALUES (NULL) RETURNING id,note",
                        extended,
                        b'I'
                    )),
                    vec![row(id, None)]
                );
            }
            send(&mut a, b'X', &[]);
            drop(a);
            assert_eq!(
                rows(&ok(&mut b, snapshot, extended, b'I')),
                vec![
                    row("10", Some("seed")),
                    row("12", Some("after")),
                    row("13", None),
                    row("14", None)
                ]
            );
            value(&mut b, "SELECT 1 AS ok", Some(1), extended, b'I');
            ok(&mut b, "DROP TABLE public.identity_failure", false, b'I');
            send(&mut b, b'X', &[]);
            service.close();
            assert!(TcpStream::connect(addr).is_err());
            eprintln!("pg11_28 extended={extended} transaction={transaction} passed");
        }
    }
}

#[test]
fn pg11_34_implicit_identity_transaction() {
    fn insert(socket: &mut TcpStream, name: &str) -> (u8, Vec<u8>) {
        parse(
            socket,
            name,
            "INSERT INTO identity_sync(note) VALUES ('seed') RETURNING id,note",
            &[],
        );
        assert_eq!(read(socket).0, b'1');
        let body = [name.as_bytes(), b"\0", name.as_bytes(), b"\0\0\0\0\0\0\0"].concat();
        send(socket, b'B', &body);
        assert_eq!(read(socket).0, b'2');
        execute(socket, name);
        loop {
            let message = read(socket);
            if matches!(message.0, b'C' | b'E') {
                return message;
            }
        }
    }
    for scenario in [
        "commit",
        "execute_error",
        "parse_error",
        "disconnect",
        "explicit",
        "explicit_error",
    ] {
        let (service, addr) = start();
        let mut a = connect(addr);
        let mut b = connect(addr);
        assert!(!query(&mut a,"CREATE TABLE identity_sync(id bigint GENERATED ALWAYS AS IDENTITY (START 10),note text UNIQUE)").iter().any(|m| m.0==b'E'));
        let explicit = scenario.starts_with("explicit");
        if explicit {
            assert_eq!(query(&mut a, "BEGIN").last().unwrap(), &(b'Z', vec![b'T']));
        }
        assert_eq!(insert(&mut a, "first").0, b'C');
        assert!(
            path_rows(&query(&mut b, "SELECT id,note FROM identity_sync")).is_empty(),
            "{scenario}: writes before Sync"
        );
        let error = scenario.ends_with("error");
        if scenario == "parse_error" {
            parse(&mut a, "bad", "SELECT missing_identity_column", &[]);
            let message = read(&mut a);
            assert_eq!(message.0, b'E');
            assert_eq!(error_state(&message.1), Some("42703"));
        } else if error {
            let message = insert(&mut a, "second");
            assert_eq!(message.0, b'E');
            assert_eq!(error_state(&message.1), Some("23505"));
        }
        if scenario == "disconnect" {
            send(&mut a, b'X', &[]);
            drop(a);
            a = connect(addr);
        } else {
            sync(
                &mut a,
                if explicit {
                    if error { b'E' } else { b'T' }
                } else {
                    b'I'
                },
            );
        }
        if explicit {
            assert!(path_rows(&query(&mut b, "SELECT id,note FROM identity_sync")).is_empty());
            if error {
                let m = query(&mut a, "SELECT 1");
                assert_eq!(error_state(&m[0].1), Some("25P02"));
            }
            query(&mut a, "ROLLBACK");
        }
        let rows = path_rows(&query(
            &mut b,
            "SELECT id,note FROM identity_sync ORDER BY id",
        ));
        assert_eq!(
            rows,
            if scenario == "commit" {
                vec![vec![Some("10".into()), Some("seed".into())]]
            } else {
                vec![]
            },
            "{scenario}"
        );
        let next = if scenario == "execute_error" || scenario == "explicit_error" {
            "12"
        } else {
            "11"
        };
        assert_eq!(
            path_rows(&query(
                &mut b,
                "INSERT INTO identity_sync(note) VALUES ('after') RETURNING id"
            )),
            vec![vec![Some(next.into())]],
            "{scenario}: allocation must survive rollback"
        );
        query(&mut b, "DROP TABLE identity_sync");
        send(&mut a, b'X', &[]);
        send(&mut b, b'X', &[]);
        service.close();
    }
}

/// Check complete values through two independent libpq endpoint observations.
#[test]
fn pg12_commit() {
    pg12_transaction_case("commit");
}

#[test]
fn pg12_rollback() {
    pg12_transaction_case("rollback");
}

#[test]
fn pg12_single_implicit() {
    pg12_transaction_case("single_implicit");
}

#[test]
fn pg12_repeated_begin() {
    pg12_transaction_case("repeated_begin");
}

#[test]
fn pg12_outside_end() {
    pg12_transaction_case("outside_end");
}

#[test]
fn pg12_disconnect() {
    pg12_transaction_case("disconnect");
}

#[test]
fn pg12_old_portal() {
    pg12_transaction_case("old_portal");
}

#[test]
fn pg12_failed_commit() {
    pg12_transaction_case("failed_commit");
}

#[test]
fn pg12_failed_rollback() {
    pg12_transaction_case("failed_rollback");
}

#[test]
fn pg12_extended_error() {
    pg12_transaction_case("extended_error");
}

#[test]
fn pg12_extended_success() {
    pg12_transaction_case("extended_success");
}

#[test]
fn pg12_query_block() {
    pg12_transaction_case("query_block");
}

#[test]
fn pg12_savepoint_gate() {
    pg12_transaction_case("savepoint_gate");
}

#[test]
fn pg12_database_ddl_gate() {
    pg12_transaction_case("database_ddl_gate");
}

#[test]
fn pg12_other_ddl_gate() {
    pg12_transaction_case("other_ddl_gate");
}

#[test]
fn pg12_table_ddl_gate() {
    pg12_transaction_case("table_ddl_gate");
}

#[test]
fn pg12_explicit_sync() {
    pg12_transaction_case("explicit_sync");
}

#[test]
fn pg12_active_cancel() {
    pg12_transaction_case("active_cancel");
}

fn pg12_transaction_case(case: &str) {
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "PG18_REFERENCE_DSN is required (no skip)"
    );
    let (service, addr, domain) = start_with_domain();
    struct Close(Arc<PgService>);
    impl Drop for Close {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let guard = Close(service);
    let database = format!("pg12_{case}_{}_{}", std::process::id(), addr.port());
    let mut admin = connect(addr);
    let created = query(&mut admin, &format!("CREATE DATABASE {database}"));
    assert_eq!(created[0].0, b'C', "{created:?}");
    // Reuse the existing DataRow decoder; inspect every RowDescription field
    // needed by this integer/NULL contract rather than accepting row counts.
    let probe = query(&mut admin, "SELECT 1::int4 AS id, NULL::int4 AS value");
    assert_eq!(path_rows(&probe), vec![vec![Some("1".into()), None]]);
    let description = &probe.iter().find(|m| m.0 == b'T').unwrap().1;
    assert_eq!(i16::from_be_bytes(description[..2].try_into().unwrap()), 2);
    let mut offset = 2;
    for name in [b"id".as_slice(), b"value".as_slice()] {
        let end = offset + description[offset..].iter().position(|b| *b == 0).unwrap();
        assert_eq!(&description[offset..end], name);
        let field = &description[end + 1..end + 19];
        assert_eq!(u32::from_be_bytes(field[6..10].try_into().unwrap()), 23);
        assert_eq!(i16::from_be_bytes(field[10..12].try_into().unwrap()), 4);
        assert_eq!(i32::from_be_bytes(field[12..16].try_into().unwrap()), -1);
        assert_eq!(i16::from_be_bytes(field[16..18].try_into().unwrap()), 0);
        offset = end + 19;
    }
    assert_eq!(offset, description.len());
    let barrier = std::env::temp_dir().join(format!("{database}_cleanup"));
    let ddl_snapshot = barrier.with_extension("ddl");
    let ddl_reply = barrier.with_extension("reply");
    let cancel_arm = barrier.with_extension("arm");
    let cancel_entered = barrier.with_extension("entered");
    let cancel_release = barrier.with_extension("release");
    // Existing shared-session injection runs after statement entry. Only this
    // test's explicitly armed request pauses; storage and query results stay real.
    let cancel_paths = [
        cancel_arm.clone(),
        cancel_entered.clone(),
        cancel_release.clone(),
    ];
    let pause_paths = cancel_paths.clone();
    let _pause = (case == "active_cancel").then(|| {
        astersql_testkit_testfailpoint::enable_concurrent_call(
            "github.com/pingcap/tidb/pkg/session/mockStmtSlow",
            move || {
                if !pause_paths[0].exists() {
                    return;
                }
                std::fs::remove_file(&pause_paths[0]).unwrap();
                std::fs::write(&pause_paths[1], "shared statement entered").unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(15);
                while !pause_paths[2].exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "cancel barrier not released"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                std::fs::remove_file(&pause_paths[2]).unwrap();
            },
        )
    });
    let mut child = std::process::Command::new("python3")
        .env("PG12_DDL_SNAPSHOT", &ddl_snapshot)
        .env("PG12_CANCEL_BARRIER", &barrier)
        .env("PG12_CLEANUP_BARRIER", &barrier)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/pg12_transaction_libpq.py"
        ))
        .args([
            "--case",
            case,
            "--host",
            "127.0.0.1",
            "--port",
            &addr.port().to_string(),
            "--database",
            &database,
        ])
        .spawn()
        .expect("Python3 required");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(100);
    while child.try_wait().expect("poll client").is_none() {
        // The surviving connections are Rust admin, Python admin and B.
        // Socket removal follows synchronous context.close(), so both counts
        // reaching three confirms rollback has completed before observation.
        if ddl_snapshot.exists() {
            // Read the real canonical schema after the client's completed SQL;
            // the handshake never changes execution or returns query results.
            let version = domain.info_schema().SchemaMetaVersion();
            std::fs::write(&ddl_reply, version.to_string()).unwrap();
            std::fs::remove_file(&ddl_snapshot).unwrap();
        }
        let (active, sockets, _) = guard.0.resource_counts();
        if barrier.exists() && active == 3 && sockets == 3 {
            std::fs::remove_file(&barrier).unwrap();
        }
        if std::time::Instant::now() >= deadline {
            child.kill().expect("stop timed out client");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // Failure/timeout also releases an armed execution before server shutdown.
    if case == "active_cancel" {
        let _ = std::fs::write(&cancel_release, "cleanup");
    }
    let output = child.wait_with_output();
    let _ = std::fs::remove_file(&barrier);
    let _ = std::fs::remove_file(&ddl_snapshot);
    let _ = std::fs::remove_file(&ddl_reply);
    for path in &cancel_paths {
        let _ = std::fs::remove_file(path);
    }
    let cleanup = query(&mut admin, &format!("DROP DATABASE {database}"));
    send(&mut admin, b'X', &[]);
    drop(admin);
    guard.0.close();
    assert_eq!(guard.0.resource_counts(), (0, 0, 0), "PG resources leaked");
    drop(guard);
    assert!(TcpStream::connect(addr).is_err(), "PG listener leaked");
    assert_eq!(cleanup[0].0, b'C', "{cleanup:?}");
    let output = output.expect("Python3 required");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// PG recovery must not alter a concurrent native MySQL transaction.
#[test]
fn pg12_mysql_dml_coexist() {
    use crate::mysql_compat_test_support::{
        CLIENT_DEPRECATE_EOF, MysqlTestClient, TextResultSet, TextValue, WireResponse,
    };
    fn result(response: WireResponse) -> TextResultSet {
        let WireResponse::ResultSet(r) = response else {
            panic!("{response:?}")
        };
        assert_eq!(r.warnings, 0);
        r
    }
    fn ok(client: &mut MysqlTestClient, sql: &str) {
        let response = client.query(sql).unwrap();
        println!("MySQL {sql}: {response:?}");
        assert!(matches!(response, WireResponse::Ok(_)), "{response:?}");
    }
    fn observe(
        client: &mut MysqlTestClient,
        expected: &[(i32, i32)],
        transaction: bool,
    ) -> TextResultSet {
        let r = result(
            client
                .query("SELECT id,value FROM tx_contract_mysql ORDER BY id")
                .unwrap(),
        );
        println!("MySQL observation: {r:?}");
        let rows: Vec<_> = expected
            .iter()
            .map(|(id, value)| {
                vec![
                    TextValue::Bytes(id.to_string().into_bytes()),
                    TextValue::Bytes(value.to_string().into_bytes()),
                ]
            })
            .collect();
        assert_eq!(r.rows, rows);
        assert_eq!(r.status & 3, 2 | u16::from(transaction));
        r
    }
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "reference required"
    );
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = crate::pg_client_integration_test::start_client_server(domain, Some(0));
    struct Close(Arc<crate::server::Server>);
    impl Drop for Close {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let guard = Close(server);
    let mysql_addr = guard.0.listener_addr().unwrap();
    let pg_addr = guard.0.postgres_listener_addr().unwrap();
    let database = format!("pg12_mysql_{}_{}", std::process::id(), mysql_addr.port());
    let mut m =
        MysqlTestClient::connect(mysql_addr, CLIENT_DEPRECATE_EOF, Some("test"), &[]).unwrap();
    ok(&mut m, &format!("CREATE DATABASE {database}"));
    ok(&mut m, &format!("USE {database}"));
    let mut n =
        MysqlTestClient::connect(mysql_addr, CLIENT_DEPRECATE_EOF, Some(&database), &[]).unwrap();
    println!(
        "MySQL client=repository wire client; handshake={:?}; storage=CreateAnalyzeSession; SHA={}",
        m.handshake,
        String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout
        )
        .unwrap()
    );
    let config_sql = "SELECT version(),@@sql_mode,@@transaction_isolation,DATABASE()";
    let mut configurations = Vec::new();
    for client in [&mut m, &mut n] {
        ok(client, "SET autocommit=1");
        let configuration = result(client.query(config_sql).unwrap());
        println!("MySQL configuration: {configuration:?}");
        configurations.push(configuration);
    }
    ok(
        &mut m,
        "CREATE TABLE tx_contract_mysql (id INT PRIMARY KEY,value INT NOT NULL)",
    );
    ok(&mut m, "INSERT INTO tx_contract_mysql VALUES (1,10),(2,20)");
    let s0 = [(1, 10), (2, 20)];
    let baseline = observe(&mut m, &s0, false);
    observe(&mut n, &s0, false);
    let prepared = m
        .prepare("SELECT id,value FROM tx_contract_mysql ORDER BY id")
        .unwrap();
    assert_eq!(prepared.parameter_count, 0);
    let mut payload = prepared.statement_id.to_le_bytes().to_vec();
    payload.push(0);
    payload.extend_from_slice(&1u32.to_le_bytes());
    assert_eq!(result(m.execute_prepared(&payload).unwrap()), baseline);
    let mut scalar = result(m.query("SELECT 1 AS ok,NULL AS absent WHERE 1=1").unwrap());
    assert_eq!(
        scalar.rows,
        vec![vec![TextValue::Bytes(b"1".to_vec()), TextValue::Null]]
    );
    assert!(
        result(
            m.query("SELECT id,value FROM tx_contract_mysql WHERE id=99")
                .unwrap()
        )
        .rows
        .is_empty()
    );
    ok(&mut m, "BEGIN");
    ok(&mut m, "UPDATE tx_contract_mysql SET value=21 WHERE id=2");
    let own = observe(&mut m, &[(1, 10), (2, 21)], true);
    scalar.status = own.status;
    observe(&mut n, &s0, false);
    // Establish MySQL's own duplicate-key continuation baseline before PG work.
    let failure = m
        .query("INSERT INTO tx_contract_mysql VALUES (1,99)")
        .unwrap();
    assert!(matches!(failure, WireResponse::Err(_)), "{failure:?}");
    println!("MySQL native error: {failure:?}");
    assert_eq!(observe(&mut m, &[(1, 10), (2, 21)], true), own);
    for case in [
        "commit",
        "failed_rollback",
        "explicit_sync",
        "extended_error",
    ] {
        let pg_database = format!("{database}_{case}");
        ok(&mut n, &format!("CREATE DATABASE {pg_database}"));
        let output = std::process::Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg12_transaction_libpq.py"
            ))
            .args([
                "--case",
                case,
                "--host",
                "127.0.0.1",
                "--port",
                &pg_addr.port().to_string(),
                "--database",
                &pg_database,
            ])
            .output()
            .unwrap();
        println!("{}", String::from_utf8_lossy(&output.stdout));
        ok(&mut n, &format!("DROP DATABASE {pg_database}"));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            m.query("INSERT INTO tx_contract_mysql VALUES (1,99)")
                .unwrap(),
            failure
        );
        let mut m_config = configurations[0].clone();
        m_config.status = own.status;
        assert_eq!(result(m.query(config_sql).unwrap()), m_config);
        assert_eq!(result(n.query(config_sql).unwrap()), configurations[1]);
        assert_eq!(observe(&mut m, &[(1, 10), (2, 21)], true), own);
        assert_eq!(result(m.execute_prepared(&payload).unwrap()), own);
        assert_eq!(observe(&mut n, &s0, false), baseline);
        assert_eq!(
            result(m.query("SELECT 1 AS ok,NULL AS absent WHERE 1=1").unwrap()),
            scalar
        );
    }
    ok(&mut m, "ROLLBACK");
    assert_eq!(observe(&mut m, &s0, false), baseline);
    assert_eq!(result(m.execute_prepared(&payload).unwrap()), baseline);
    observe(&mut n, &s0, false);
    ok(&mut m, "BEGIN");
    ok(&mut m, "INSERT INTO tx_contract_mysql VALUES (5,50)");
    observe(&mut n, &s0, false);
    ok(&mut m, "COMMIT");
    observe(&mut n, &[(1, 10), (2, 20), (5, 50)], false);
    m.close_prepared(prepared.statement_id).unwrap();
    ok(&mut m, "ROLLBACK");
    ok(&mut n, "ROLLBACK");
    ok(&mut m, "DROP TABLE tx_contract_mysql");
    ok(&mut m, "USE test");
    ok(&mut n, "USE test");
    ok(&mut m, &format!("DROP DATABASE {database}"));
    drop(m);
    drop(n);
    guard.0.close();
    assert!(TcpStream::connect(mysql_addr).is_err());
    assert!(TcpStream::connect(pg_addr).is_err());
}

/// PG DDL gates preserve concurrent MySQL transactions and native implicit DDL commits.
#[test]
fn pg12_mysql_ddl_coexist() {
    use crate::mysql_compat_test_support::{
        CLIENT_DEPRECATE_EOF, MysqlTestClient, TextResultSet, TextValue, WireResponse,
    };
    fn result(response: WireResponse) -> TextResultSet {
        let WireResponse::ResultSet(r) = response else {
            panic!("{response:?}")
        };
        assert_eq!(r.warnings, 0);
        r
    }
    fn ok(client: &mut MysqlTestClient, sql: &str) {
        let response = client.query(sql).unwrap();
        println!("MySQL {sql}: {response:?}");
        assert!(matches!(response, WireResponse::Ok(_)), "{response:?}");
    }
    fn observe(
        client: &mut MysqlTestClient,
        expected: &[(i32, i32)],
        transaction: bool,
    ) -> TextResultSet {
        let r = result(
            client
                .query("SELECT id,value FROM tx_contract_mysql ORDER BY id")
                .unwrap(),
        );
        println!("MySQL observation: {r:?}");
        let rows: Vec<_> = expected
            .iter()
            .map(|(id, value)| {
                vec![
                    TextValue::Bytes(id.to_string().into_bytes()),
                    TextValue::Bytes(value.to_string().into_bytes()),
                ]
            })
            .collect();
        assert_eq!(r.rows, rows);
        assert_eq!(r.status & 3, 2 | u16::from(transaction));
        r
    }
    fn native_round(
        m: &mut MysqlTestClient,
        n: &mut MysqlTestClient,
        payload: &[u8],
    ) -> (TextResultSet, Vec<TextResultSet>) {
        ok(m, "UPDATE tx_contract_mysql SET value=10 WHERE id=1");
        ok(m, "BEGIN");
        ok(m, "UPDATE tx_contract_mysql SET value=13 WHERE id=1");
        observe(m, &[(1, 13)], true);
        observe(n, &[(1, 10)], false);
        ok(m, "CREATE TABLE txddl_mysql_ddl (id INT PRIMARY KEY)");
        ok(m, "ROLLBACK");
        let committed = observe(m, &[(1, 13)], false);
        assert_eq!(result(m.execute_prepared(&payload).unwrap()), committed);
        observe(n, &[(1, 13)], false);
        let mut directories = Vec::new();
        for client in [&mut *m, &mut *n] {
            let directory = result(client.query("SHOW TABLES").unwrap());
            println!("MySQL native DDL directory: {directory:?}");
            directories.push(directory.clone());
            assert!(
                directory
                    .rows
                    .iter()
                    .any(|r| r == &vec![TextValue::Bytes(b"txddl_mysql_ddl".to_vec())])
            );
        }
        ok(m, "DROP TABLE txddl_mysql_ddl");
        (committed, directories)
    }
    assert!(
        std::env::var_os("PG18_REFERENCE_DSN").is_some(),
        "reference required"
    );
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = crate::pg_client_integration_test::start_client_server(domain.clone(), Some(0));
    struct Close(Arc<crate::server::Server>);
    impl Drop for Close {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let guard = Close(server);
    let mysql_addr = guard.0.listener_addr().unwrap();
    let pg_addr = guard.0.postgres_listener_addr().unwrap();
    let database = format!(
        "pg12_ddl_mysql_{}_{}",
        std::process::id(),
        mysql_addr.port()
    );
    let mut m =
        MysqlTestClient::connect(mysql_addr, CLIENT_DEPRECATE_EOF, Some("test"), &[]).unwrap();
    ok(&mut m, &format!("CREATE DATABASE {database}"));
    ok(&mut m, &format!("USE {database}"));
    let mut n =
        MysqlTestClient::connect(mysql_addr, CLIENT_DEPRECATE_EOF, Some(&database), &[]).unwrap();
    println!(
        "MySQL client=repository wire client; handshake={:?}; storage=CreateAnalyzeSession; SHA={}",
        m.handshake,
        String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout
        )
        .unwrap()
    );
    let config_sql = "SELECT version(),@@sql_mode,@@transaction_isolation,DATABASE()";
    let mut configurations = Vec::new();
    for client in [&mut m, &mut n] {
        ok(client, "SET autocommit=1");
        let configuration = result(client.query(config_sql).unwrap());
        println!("MySQL configuration: {configuration:?}");
        configurations.push(configuration);
    }
    ok(
        &mut m,
        "CREATE TABLE tx_contract_mysql (id INT PRIMARY KEY,value INT NOT NULL)",
    );
    ok(&mut m, "INSERT INTO tx_contract_mysql VALUES (1,10)");
    let s0 = [(1, 10)];
    let baseline = observe(&mut m, &s0, false);
    observe(&mut n, &s0, false);
    let prepared = m
        .prepare("SELECT id,value FROM tx_contract_mysql ORDER BY id")
        .unwrap();
    assert_eq!(prepared.parameter_count, 0);
    let mut payload = prepared.statement_id.to_le_bytes().to_vec();
    payload.push(0);
    payload.extend_from_slice(&1u32.to_le_bytes());
    assert_eq!(result(m.execute_prepared(&payload).unwrap()), baseline);
    let mut scalar = result(m.query("SELECT 1 AS ok,NULL AS absent WHERE 1=1").unwrap());
    assert_eq!(
        scalar.rows,
        vec![vec![TextValue::Bytes(b"1".to_vec()), TextValue::Null]]
    );
    assert!(
        result(
            m.query("SELECT id,value FROM tx_contract_mysql WHERE id=99")
                .unwrap()
        )
        .rows
        .is_empty()
    );
    let native_baseline = native_round(&mut m, &mut n, &payload);
    ok(&mut m, "UPDATE tx_contract_mysql SET value=10 WHERE id=1");
    ok(&mut m, "BEGIN");
    ok(&mut m, "UPDATE tx_contract_mysql SET value=12 WHERE id=1");
    let own = observe(&mut m, &[(1, 12)], true);
    scalar.status = own.status;
    observe(&mut n, &s0, false);
    // Establish MySQL's own duplicate-key continuation baseline before PG work.
    let failure = m
        .query("INSERT INTO tx_contract_mysql VALUES (1,99)")
        .unwrap();
    assert!(matches!(failure, WireResponse::Err(_)), "{failure:?}");
    println!("MySQL native error: {failure:?}");
    assert_eq!(observe(&mut m, &[(1, 12)], true), own);
    for case in ["mysql_ddl_coexist"] {
        let pg_database = format!("{database}_{case}");
        ok(&mut n, &format!("CREATE DATABASE {pg_database}"));
        let snapshot = std::env::temp_dir().join(format!("{database}_ddl"));
        let reply = snapshot.with_extension("reply");
        let mut child = std::process::Command::new("python3")
            .env("PG12_DDL_SNAPSHOT", &snapshot)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/pg12_transaction_libpq.py"
            ))
            .args([
                "--case",
                case,
                "--host",
                "127.0.0.1",
                "--port",
                &pg_addr.port().to_string(),
                "--database",
                &pg_database,
            ])
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(100);
        while child.try_wait().unwrap().is_none() {
            if snapshot.exists() {
                std::fs::write(&reply, domain.info_schema().SchemaMetaVersion().to_string())
                    .unwrap();
                std::fs::remove_file(&snapshot).unwrap();
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = child.wait_with_output().unwrap();
        let _ = std::fs::remove_file(&snapshot);
        let _ = std::fs::remove_file(&reply);
        println!("{}", String::from_utf8_lossy(&output.stdout));
        ok(&mut n, &format!("DROP DATABASE {pg_database}"));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            m.query("INSERT INTO tx_contract_mysql VALUES (1,99)")
                .unwrap(),
            failure
        );
        let mut m_config = configurations[0].clone();
        m_config.status = own.status;
        assert_eq!(result(m.query(config_sql).unwrap()), m_config);
        assert_eq!(result(n.query(config_sql).unwrap()), configurations[1]);
        assert_eq!(observe(&mut m, &[(1, 12)], true), own);
        assert_eq!(result(m.execute_prepared(&payload).unwrap()), own);
        assert_eq!(observe(&mut n, &s0, false), baseline);
        assert_eq!(
            result(m.query("SELECT 1 AS ok,NULL AS absent WHERE 1=1").unwrap()),
            scalar
        );
    }
    ok(&mut m, "ROLLBACK");
    assert_eq!(observe(&mut m, &s0, false), baseline);
    assert_eq!(result(m.execute_prepared(&payload).unwrap()), baseline);
    observe(&mut n, &s0, false);
    ok(&mut m, "BEGIN");
    ok(&mut m, "INSERT INTO tx_contract_mysql VALUES (5,50)");
    observe(&mut n, &s0, false);
    ok(&mut m, "COMMIT");
    observe(&mut n, &[(1, 10), (5, 50)], false);
    ok(&mut m, "DELETE FROM tx_contract_mysql WHERE id=5");
    assert_eq!(native_round(&mut m, &mut n, &payload), native_baseline);
    m.close_prepared(prepared.statement_id).unwrap();
    ok(&mut m, "ROLLBACK");
    ok(&mut n, "ROLLBACK");
    ok(&mut m, "DROP TABLE tx_contract_mysql");
    ok(&mut m, "USE test");
    ok(&mut n, "USE test");
    ok(&mut m, &format!("DROP DATABASE {database}"));
    drop(m);
    drop(n);
    guard.0.close();
    assert!(TcpStream::connect(mysql_addr).is_err());
    assert!(TcpStream::connect(pg_addr).is_err());
}

#[test]
fn cat14_59_xid_lifecycle() {
    struct RuntimeGuard(Arc<PgService>, Arc<astersql_domain::Domain>);
    impl Drop for RuntimeGuard {
        fn drop(&mut self) {
            self.0.close();
            self.1.close();
        }
    }
    fn xid(socket: &mut TcpStream) -> u64 {
        let messages = query(
            socket,
            "SELECT pg_catalog.txid_current(), pg_catalog.txid_current()",
        );
        assert!(!messages.iter().any(|m| m.0 == b'E'), "{messages:?}");
        let row = &messages.iter().find(|m| m.0 == b'D').unwrap().1;
        let mut pos = 2;
        let mut values = Vec::new();
        for _ in 0..2 {
            let len = i32::from_be_bytes(row[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            values.push(
                std::str::from_utf8(&row[pos..pos + len])
                    .unwrap()
                    .parse::<u64>()
                    .unwrap(),
            );
            pos += len;
        }
        assert_eq!(
            values[0], values[1],
            "one logical transaction must have one identity"
        );
        assert!(
            (3..=u32::MAX as u64).contains(&values[0]),
            "PG XID must be independent of native TSO: {values:?}"
        );
        values[0]
    }
    let (service, addr, domain) = start_with_domain();
    let _runtime = RuntimeGuard(service.clone(), domain.clone());
    let observer = astersql_session::runtime::ConcreteSession::new_with_dialect(
        domain.clone(),
        astersql_parser_ast::SqlDialect::PostgreSQL,
    );
    assert_eq!(observer.pg_current_xid(), None);
    assert_eq!(observer.pg_xid_current_count().unwrap(), 2);
    observer.execute("BEGIN").unwrap();
    observer.execute("SELECT 1").unwrap();
    assert_eq!(
        observer.pg_current_xid(),
        None,
        "BEGIN and ordinary reads allocate no PG identity"
    );
    observer.execute("ROLLBACK").unwrap();
    assert_eq!(observer.pg_xid_current_count().unwrap(), 2);
    drop(observer);
    let mut first = connect(addr);
    let mut second = connect(addr);
    let implicit = xid(&mut first);
    assert_eq!(xid(&mut first), implicit + 1);
    query(&mut first, "BEGIN");
    let older = xid(&mut first);
    assert_eq!(xid(&mut first), older);
    let capture: serde_json::Value =
        serde_json::from_str(include_str!("testdata/cat14_58/requests.json")).unwrap();
    let sql = capture["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["number"] == 7)
        .unwrap()["sql"]
        .as_str()
        .unwrap();
    let frozen = query(&mut first, sql);
    let row = &frozen
        .iter()
        .find(|m| m.0 == b'D')
        .expect("frozen DataGrip txid template returns a row")
        .1;
    assert_eq!(&row[6..], older.to_string().as_bytes());
    query(&mut second, "BEGIN");
    let newer = xid(&mut second);
    assert_eq!(newer, older + 1);
    query(&mut second, "COMMIT");
    assert_eq!(
        xid(&mut first),
        older,
        "commit order cannot change allocation order"
    );
    let error = query(&mut first, "SELECT * FROM public.cat14_59_missing");
    assert_eq!(error.last(), Some(&(b'Z', b"E".to_vec())));
    let blocked = query(&mut first, "SELECT pg_catalog.txid_current()");
    assert_eq!(error_state(&blocked[0].1), Some("25P02"));
    query(&mut first, "ROLLBACK");
    assert_eq!(
        xid(&mut first),
        newer + 1,
        "rollback cannot recycle an exposed XID"
    );
    query(&mut first, "BEGIN");
    let disconnected = xid(&mut first);
    drop(first);
    let mut reconnected = connect(addr);
    assert_eq!(xid(&mut reconnected), disconnected + 1);
    drop(reconnected);
    drop(second);
    service.close();
    // Reload Domain and SQL workers over the same storage handle: no process-local allocator.
    let storage = domain.storage_handle();
    domain.close();
    let domain = Arc::new(astersql_domain::Domain::new_with_storage_handle(
        storage,
        Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
        astersql_domain::DomainConfig::default(),
    ));
    domain.reload().unwrap();
    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let restarted = PgService::start(
        listener,
        driver,
        Arc::new(CanonicalConnectionDomain::new(domain.clone())),
        false,
    )
    .unwrap();
    let _restarted_runtime = RuntimeGuard(restarted.clone(), domain.clone());
    let mut socket = connect(addr);
    let after_restart = xid(&mut socket);
    assert_eq!(after_restart, disconnected + 2);
    eprintln!(
        "XID lifecycle: implicit={implicit}, older={older}, newer={newer}, disconnected={disconnected}, restarted={after_restart}; failed transaction SQLSTATE=25P02"
    );
    // Existing internal-transaction failpoint: failed allocation is not published;
    // a retry must reread durable state rather than reuse a tentative result.
    let allocator = astersql_session::runtime::ConcreteSession::new_with_dialect(
        domain.clone(),
        astersql_parser_ast::SqlDialect::PostgreSQL,
    );
    let fault =
        astersql_testkit_testfailpoint::enable("mockCommitErrorInNewTxn", "return(no_retry)");
    let failure = allocator.pg_allocate_xid().unwrap_err();
    assert!(
        failure.to_string().contains("mock commit error"),
        "{failure}"
    );
    drop(fault);
    assert_eq!(
        allocator.pg_xid_current_count().unwrap() as u64,
        after_restart
    );
    let retry =
        astersql_testkit_testfailpoint::enable("mockCommitErrorInNewTxn", "return(retry_once)");
    assert_eq!(
        allocator.pg_allocate_xid().unwrap() as u64,
        after_restart + 1
    );
    drop(retry);
    assert_eq!(
        allocator.pg_xid_current_count().unwrap() as u64,
        after_restart + 1
    );
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut socket = connect(addr);
                barrier.wait();
                (0..8).map(|_| xid(&mut socket)).collect::<Vec<_>>()
            })
        })
        .collect();
    barrier.wait();
    let mut ids: Vec<_> = workers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ((after_restart + 2)..(after_restart + 18)).collect::<Vec<_>>()
    );
    allocator.execute("BEGIN").unwrap();
    assert_eq!(allocator.pg_current_xid(), None);
    let current = allocator.pg_transaction_xid().unwrap();
    assert_eq!(allocator.pg_current_xid(), Some(current));
    assert_eq!(allocator.pg_transaction_xid().unwrap(), current);
    allocator.execute("COMMIT").unwrap();
    assert_eq!(allocator.pg_current_xid(), None);
    allocator.execute("BEGIN").unwrap();
    assert_eq!(allocator.pg_transaction_xid().unwrap(), current + 1);
    allocator.execute("ROLLBACK").unwrap();
    assert_eq!(allocator.pg_current_xid(), None);
    allocator.execute("BEGIN").unwrap();
    let failed_commit_xid = allocator.pg_transaction_xid().unwrap();
    allocator.InjectNextDmlCommitError("cat14_59 deterministic commit failure");
    let commit_error = allocator
        .execute("COMMIT")
        .err()
        .expect("injected commit must fail");
    assert!(
        commit_error
            .to_string()
            .contains("cat14_59 deterministic commit failure")
    );
    assert_eq!(
        allocator.pg_current_xid(),
        None,
        "a failed commit also clears the current identity"
    );
    assert_eq!(allocator.pg_xid_current_count().unwrap(), failed_commit_xid);
    allocator.execute("BEGIN").unwrap();
    assert_eq!(
        allocator.pg_transaction_xid().unwrap(),
        failed_commit_xid + 1
    );
    allocator.execute("ROLLBACK").unwrap();
    drop(allocator);
    // Seed the final available number; no wraparound or metadata writes on exhaustion.
    let key = astersql_meta::transaction_meta_string_key(b"PgTransactionID");
    domain.storage_handle().with_storage(|store| {
        let mut txn = store.Begin(&[]).unwrap();
        txn.Set(key.clone(), (u32::MAX - 1).to_string().into_bytes())
            .unwrap();
        txn.Commit(&astersql_kv::Context::default()).unwrap();
    });
    assert_eq!(xid(&mut socket), u32::MAX as u64);
    let before = domain.info_schema().SchemaMetaVersion();
    let exhausted = query(&mut socket, "SELECT pg_catalog.txid_current()");
    assert_eq!(error_state(&exhausted[0].1), Some("54000"), "{exhausted:?}");
    assert_eq!(domain.info_schema().SchemaMetaVersion(), before);
    domain.storage_handle().with_storage(|store| {
        let mut txn = store.Begin(&[]).unwrap();
        assert_eq!(
            txn.Get(&astersql_kv::Context::default(), key, &[])
                .unwrap()
                .Value,
            u32::MAX.to_string().as_bytes()
        );
        txn.Rollback().unwrap();
    });
    eprintln!(
        "retry/no_retry, failed user commit, 16 concurrent allocations, Domain reload and exhausted SQLSTATE=54000 verified"
    );
    drop(socket);
    restarted.close();
    domain.close();
}

#[test]
fn cat14_59_active_xid() {
    let (service, addr, domain) = start_with_domain();
    struct Guard(Arc<PgService>, Arc<astersql_domain::Domain>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.close();
            self.1.close();
        }
    }
    let _guard = Guard(service.clone(), domain.clone());
    let mut writer = connect(addr);
    let mut reader = connect(addr);
    let capture: serde_json::Value =
        serde_json::from_str(include_str!("testdata/cat14_58/requests.json")).unwrap();
    let sql = capture["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["number"] == 6)
        .unwrap()["sql"]
        .as_str()
        .unwrap();
    fn value(messages: &[(u8, Vec<u8>)]) -> Option<String> {
        assert!(!messages.iter().any(|m| m.0 == b'E'), "{messages:?}");
        messages
            .iter()
            .find(|m| m.0 == b'D')
            .map(|m| String::from_utf8(m.1[6..].to_vec()).unwrap())
    }
    assert_eq!(value(&query(&mut reader, sql)), None);
    query(&mut writer, "BEGIN");
    let xid = value(&query(&mut writer, "SELECT pg_catalog.txid_current()")).unwrap();
    assert_eq!(
        value(&query(&mut reader, sql)),
        Some(xid.clone()),
        "assigned read-only XID must be visible to another connection"
    );
    query(&mut reader, "BEGIN");
    let newer = value(&query(&mut reader, "SELECT pg_catalog.txid_current()")).unwrap();
    assert_ne!(newer, xid);
    assert_eq!(value(&query(&mut reader, sql)), Some(xid.clone()));
    query(&mut reader, "COMMIT");
    assert_eq!(value(&query(&mut reader, sql)), Some(xid.clone()));
    query(&mut writer, "COMMIT");
    assert_eq!(value(&query(&mut reader, sql)), None);
    query(&mut writer, "BEGIN");
    value(&query(&mut writer, "SELECT pg_catalog.txid_current()"));
    query(&mut writer, "ROLLBACK");
    assert_eq!(value(&query(&mut reader, sql)), None);
    query(&mut writer, "BEGIN");
    value(&query(&mut writer, "SELECT pg_catalog.txid_current()"));
    let error = query(&mut writer, "SELECT * FROM public.cat14_59_absent");
    assert_eq!(error.last(), Some(&(b'Z', b"E".to_vec())));
    assert_eq!(
        value(&query(&mut reader, sql)),
        None,
        "PG abort releases XID lock before ROLLBACK"
    );
    assert_eq!(
        error_state(&query(&mut writer, "SELECT 1")[0].1),
        Some("25P02")
    );
    query(&mut writer, "ROLLBACK");
    query(&mut writer, "BEGIN");
    let disconnected = value(&query(&mut writer, "SELECT pg_catalog.txid_current()")).unwrap();
    drop(writer);
    for attempt in 0..100 {
        if value(&query(&mut reader, sql)).is_none() {
            break;
        }
        assert!(attempt < 99, "disconnected XID {disconnected} remains");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Real session workers on two Domains share storage and a lease-backed
    // cluster registry. MemoryEtcd controls transport faults, never SQL results.
    let etcd = Arc::new(astersql_domain_serverinfo::MemoryEtcdClient::default());
    let options = [astersql_domain_serverinfo::SyncerOption::WithoutStatusEndpointClaim];
    domain
        .install_server_info_syncer("batch5-a".into(), etcd.clone(), &options)
        .unwrap();
    let remote = Arc::new(astersql_domain::Domain::new_with_storage_handle(
        domain.storage_handle(),
        Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
        astersql_domain::DomainConfig::default(),
    ));
    remote.reload().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let remote_addr = listener.local_addr().unwrap();
    // Distinct real listeners must advertise distinct SQL addresses; otherwise
    // the existing stale-node cleanup correctly evicts the first registration.
    let config = astersql_domain_serverinfo::GetGlobalServerConfig();
    struct RestoreConfig(astersql_domain_serverinfo::ServerConfig);
    impl Drop for RestoreConfig {
        fn drop(&mut self) {
            astersql_domain_serverinfo::SetGlobalServerConfig(self.0.clone());
        }
    }
    let restore_config = RestoreConfig(config.clone());
    let mut remote_config = config;
    remote_config.Port = u32::from(remote_addr.port());
    astersql_domain_serverinfo::SetGlobalServerConfig(remote_config);
    remote
        .install_server_info_syncer("batch5-b".into(), etcd.clone(), &options)
        .unwrap();
    drop(restore_config);
    let remote_service = PgService::start(
        listener,
        Arc::new(ConcreteSessionDriver::new_for_test(
            remote.clone(),
            BootstrapAuthMode::InsecureRootOnly,
        )),
        Arc::new(CanonicalConnectionDomain::new(remote.clone())),
        false,
    )
    .unwrap();
    let _remote_guard = Guard(remote_service, remote.clone());
    let mut other = connect(remote_addr);
    query(&mut reader, "BEGIN");
    let older = value(&query(&mut reader, "SELECT pg_catalog.txid_current()")).unwrap();
    assert_eq!(value(&query(&mut other, sql)), Some(older.clone()));
    query(&mut other, "BEGIN");
    let later = value(&query(&mut other, "SELECT pg_catalog.txid_current()")).unwrap();
    assert_eq!(
        later.parse::<u32>().unwrap(),
        older.parse::<u32>().unwrap() + 1
    );
    assert_eq!(value(&query(&mut other, sql)), Some(older.clone()));
    // age() is int4 and uses our own XID in an assigned transaction.
    assert_eq!(
        value(&query(
            &mut other,
            "SELECT transactionid FROM pg_catalog.pg_locks ORDER BY transactionid LIMIT 1"
        )),
        Some(older.clone())
    );
    let age = query(
        &mut other,
        &format!("SELECT pg_catalog.age('{older}'::xid)"),
    );
    assert_eq!(value(&age), Some("1".into()));
    let description = &age.iter().find(|m| m.0 == b'T').unwrap().1;
    let name_end = description[2..].iter().position(|b| *b == 0).unwrap() + 2;
    assert_eq!(
        u32::from_be_bytes(description[name_end + 7..name_end + 11].try_into().unwrap()),
        23
    );
    for reserved in [0, 1, 2] {
        assert_eq!(
            value(&query(
                &mut other,
                &format!("SELECT pg_catalog.age('{reserved}'::xid)")
            )),
            Some(i32::MAX.to_string())
        );
    }
    let null = query(&mut other, "SELECT pg_catalog.age(NULL::xid)");
    assert!(!null.iter().any(|m| m.0 == b'E'), "{null:?}");
    assert_eq!(
        &null.iter().find(|m| m.0 == b'D').unwrap().1[2..6],
        &(-1i32).to_be_bytes()
    );
    let high = later.parse::<u32>().unwrap().wrapping_sub(u32::MAX) as i32;
    assert_eq!(
        value(&query(
            &mut other,
            "SELECT pg_catalog.age('4294967295'::xid)"
        )),
        Some(high.to_string())
    );
    // Prepared age(xid) reuses the registered XID parameter identity.
    parse(
        &mut other,
        "pg_age",
        "SELECT pg_catalog.age($1::xid)",
        &[28],
    );
    assert_eq!(read(&mut other).0, b'1');
    bind_int(
        &mut other,
        "pg_age_portal",
        "pg_age",
        older.parse().unwrap(),
    );
    assert_eq!(read(&mut other).0, b'2');
    execute(&mut other, "pg_age_portal");
    let message = read(&mut other);
    assert_eq!(message.0, b'D', "{message:?}");
    assert_eq!(&message.1[6..], b"1");
    assert_eq!(read(&mut other).0, b'C');
    sync(&mut other, b'T');
    // Binary xid parameter preserves the full unsigned range; binary int4 age.
    let mut body = b"pg_age_binary\0pg_age\0".to_vec();
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&4i32.to_be_bytes());
    body.extend_from_slice(&u32::MAX.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    send(&mut other, b'B', &body);
    assert_eq!(read(&mut other).0, b'2');
    execute(&mut other, "pg_age_binary");
    let row = read(&mut other);
    assert_eq!(row.0, b'D', "{row:?}");
    assert_eq!(&row.1[6..], &high.to_be_bytes());
    assert_eq!(read(&mut other).0, b'C');
    sync(&mut other, b'T');
    query(&mut other, "COMMIT");
    assert_eq!(
        value(&query(&mut other, sql)),
        Some(older.clone()),
        "newer commit must retain the older remote transaction"
    );
    assert_eq!(
        value(&query(
            &mut other,
            &format!("SELECT pg_catalog.age('{older}'::xid)")
        )),
        Some("2".into()),
        "unassigned reader uses next unallocated XID"
    );
    etcd.FailNextGets(1);
    let failure = query(&mut other, sql);
    assert!(
        failure.iter().any(|m| m.0 == b'E'),
        "remote failure must never become empty or local-only: {failure:?}"
    );
    assert_eq!(
        error_state(&failure.iter().find(|m| m.0 == b'E').unwrap().1),
        Some("XX000")
    );
    assert_eq!(value(&query(&mut other, sql)), Some(older.clone()));
    query(&mut reader, "ROLLBACK");
    assert_eq!(value(&query(&mut other, sql)), None);
    // Lost ownership cannot publish a new XID or commit an existing one.
    query(&mut other, "BEGIN");
    value(&query(&mut other, "SELECT pg_catalog.txid_current()"));
    let staged = query(&mut other, "CREATE SCHEMA batch5_lost_lease");
    assert!(!staged.iter().any(|m| m.0 == b'E'), "{staged:?}");
    remote
        .server_info_syncer()
        .unwrap()
        .lock()
        .unwrap()
        .RevokeSession();
    let lost = query(&mut other, "COMMIT");
    assert!(lost.iter().any(|m| m.0 == b'E'), "{lost:?}");
    assert_eq!(lost.last(), Some(&(b'Z', b"I".to_vec())));
    assert_eq!(value(&query(&mut reader, sql)), None);
    assert_eq!(
        value(&query(
            &mut reader,
            "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname = 'batch5_lost_lease'"
        )),
        None,
        "lost registration must rollback actual catalog writes"
    );
    query(&mut other, "BEGIN");
    let denied = query(&mut other, "SELECT pg_catalog.txid_current()");
    assert!(denied.iter().any(|m| m.0 == b'E'), "{denied:?}");
    query(&mut other, "ROLLBACK");
    for (statement, expected) in [
        ("SELECT pg_catalog.age(1)", "42883"),
        ("SELECT pg_catalog.age(NULL)", "42725"),
        ("SELECT pg_catalog.age('4294967296'::xid)", "22003"),
    ] {
        let error = query(&mut reader, statement);
        assert_eq!(
            error_state(
                &error
                    .iter()
                    .find(|m| m.0 == b'E')
                    .expect("invalid signature or bound must fail")
                    .1
            ),
            Some(expected),
            "{statement}: {error:?}"
        );
    }
    eprintln!(
        "active PG XIDs: same-node older={xid}, newer={newer}, disconnected={disconnected}; cross-Domain older={older}, newer={later}; transport failure=XX000; lost lease fenced; commit/rollback/error/disconnect cleaned"
    );
}

#[test]
fn pg_copy_05() {
    use crate::pg_client_integration_test::{mysql_handshake, mysql_query};

    struct CopyTxTestDriver;
    impl crate::server::ServerDriver for CopyTxTestDriver {
        fn name(&self) -> &str {
            "tidb"
        }
    }
    struct CopyTxTestDomain;
    impl crate::server::Domain for CopyTxTestDomain {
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
        Arc::new(CopyTxTestDriver),
    );
    server
        .set_connection_runtime(driver, Arc::new(CanonicalConnectionDomain::new(domain)))
        .unwrap();
    server.run(Arc::new(CopyTxTestDomain)).unwrap();

    struct DualServerGuard(Arc<crate::server::Server>);
    impl Drop for DualServerGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let server = DualServerGuard(server);
    let pg_addr = server.0.postgres_listener_addr().unwrap();
    let mysql_addr = server.0.listener_addr().unwrap();
    let pg_service = server.0.postgres_service_for_test();

    let connect_pg = |version: u32| -> TcpStream {
        let mut sock = TcpStream::connect(pg_addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut startup = version.to_be_bytes().to_vec();
        startup.extend_from_slice(
            b"user\0root\0database\0test\0client_encoding\0UTF8\0TimeZone\0UTC\0DateStyle\0ISO, MDY\0\0",
        );
        sock.write_all(&((startup.len() + 4) as u32).to_be_bytes())
            .unwrap();
        sock.write_all(&startup).unwrap();
        assert_eq!(read(&mut sock).0, b'R');
        loop {
            let (tag, body) = read(&mut sock);
            if tag == b'Z' {
                assert_eq!(body, b"I");
                return sock;
            }
        }
    };

    let mut conn_mysql = TcpStream::connect(mysql_addr).unwrap();
    conn_mysql
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    mysql_handshake(&mut conn_mysql);

    let query_ok = |sock: &mut TcpStream, sql: &str, expected_status: u8| -> Vec<(u8, Vec<u8>)> {
        let msgs = query(sock, sql);
        assert!(
            !msgs.iter().any(|m| m.0 == b'E'),
            "unexpected error for `{sql}`: {msgs:?}"
        );
        assert_eq!(
            msgs.last(),
            Some(&(b'Z', vec![expected_status])),
            "unexpected ReadyForQuery status for `{sql}`: {msgs:?}"
        );
        msgs
    };

    let start_copy_in = |sock: &mut TcpStream, sql: &str, expected_cols: i16| {
        send(sock, b'Q', &[sql.as_bytes(), b"\0"].concat());
        let (tag, body) = read(sock);
        assert_eq!(
            tag,
            b'G',
            "expected CopyInResponse G for `{sql}`, got `{}` ({body:?})",
            tag as char
        );
        let mut expected_g = vec![0u8];
        expected_g.extend_from_slice(&expected_cols.to_be_bytes());
        for _ in 0..expected_cols {
            expected_g.extend_from_slice(&0i16.to_be_bytes());
        }
        assert_eq!(body, expected_g, "G payload mismatch for `{sql}`");
    };

    let read_until_ready = |sock: &mut TcpStream| -> Vec<(u8, Vec<u8>)> {
        let mut msgs = Vec::new();
        loop {
            let msg = read(sock);
            let done = msg.0 == b'Z';
            msgs.push(msg);
            if done {
                return msgs;
            }
        }
    };

    let assert_s0_everywhere =
        |a: &mut TcpStream, b: &mut TcpStream, m: &mut TcpStream, label: &str| {
            let expected_pg = vec![vec![Some("90".into()), Some("base".into()), Some("7".into())]];
            let qa = query_ok(
                a,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            );
            assert_eq!(path_rows(&qa), expected_pg, "{label}: A must observe S0");
            let qb = query_ok(
                b,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            );
            assert_eq!(path_rows(&qb), expected_pg, "{label}: B must observe S0");
            let qm = mysql_query(
                m,
                "SELECT id, v, n FROM test.wire_copy_in_probe ORDER BY id",
            );
            assert_eq!(
                qm,
                vec![vec![
                    Some(b"90".to_vec()),
                    Some(b"base".to_vec()),
                    Some(b"7".to_vec()),
                ]],
                "{label}: MySQL must observe S0"
            );
        };

    let reset_to_s0 = |sock: &mut TcpStream| {
        query_ok(
            sock,
            "DELETE FROM public.wire_copy_in_probe WHERE id <> 90",
            b'I',
        );
    };

    let close_pg = |mut sock: TcpStream| {
        send(&mut sock, b'X', b"");
        let mut eof = [0u8; 1];
        assert_eq!(sock.read(&mut eof).unwrap(), 0);
    };

    // Create roadmap baseline fixture table S0 with DEFAULT 7 and CHECK (n > 0) outside transaction.
    let mut setup = connect_pg(196610);
    query_ok(
        &mut setup,
        "CREATE TABLE public.wire_copy_in_probe (id integer PRIMARY KEY, v text, n integer NOT NULL DEFAULT 7 CHECK (n > 0))",
        b'I',
    );
    query_ok(
        &mut setup,
        "INSERT INTO public.wire_copy_in_probe VALUES (90, 'base', 7)",
        b'I',
    );
    close_pg(setup);

    for (proto_label, version) in [("proto_3_0", 196608u32), ("proto_3_2", 196610u32)] {
        let mut conn_a = connect_pg(version);
        let mut conn_b = connect_pg(version);
        assert_s0_everywhere(
            &mut conn_a,
            &mut conn_b,
            &mut conn_mysql,
            &format!("{proto_label}/init"),
        );

        // =====================================================================
        // 1. Reordered column subset & omitted `n` receiving DEFAULT 7.
        // =====================================================================
        start_copy_in(
            &mut conn_a,
            "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"reordered_a\t1\n\\N\t2\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 2\0".to_vec()), (b'Z', b"I".to_vec())],
            "{proto_label}/1_reordered_default"
        );
        let expected_reordered = vec![
            vec![Some("1".into()), Some("reordered_a".into()), Some("7".into())],
            vec![Some("2".into()), None, Some("7".into())],
            vec![Some("90".into()), Some("base".into()), Some("7".into())],
        ];
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_a,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            expected_reordered,
            "{proto_label}/1_reordered_default A"
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            expected_reordered,
            "{proto_label}/1_reordered_default B"
        );
        assert_eq!(
            mysql_query(
                &mut conn_mysql,
                "SELECT id, v, n FROM test.wire_copy_in_probe ORDER BY id",
            ),
            vec![
                vec![
                    Some(b"1".to_vec()),
                    Some(b"reordered_a".to_vec()),
                    Some(b"7".to_vec()),
                ],
                vec![Some(b"2".to_vec()), None, Some(b"7".to_vec())],
                vec![
                    Some(b"90".to_vec()),
                    Some(b"base".to_vec()),
                    Some(b"7".to_vec()),
                ],
            ],
            "{proto_label}/1_reordered_default MySQL"
        );
        reset_to_s0(&mut conn_a);

        // Omitting both `v` and `n` gives NULL for `v` and DEFAULT 7 for `n`.
        start_copy_in(
            &mut conn_a,
            "COPY public.wire_copy_in_probe (id) FROM STDIN WITH (FORMAT text)",
            1,
        );
        send(&mut conn_a, b'd', b"3\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())],
            "{proto_label}/1_single_col_default"
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("3".into()), None, Some("7".into())],
                vec![Some("90".into()), Some("base".into()), Some("7".into())],
            ],
            "{proto_label}/1_single_col_default B"
        );
        reset_to_s0(&mut conn_a);

        // =====================================================================
        // 2. Autocommit atomicity: good prefix row(s) followed by NOT NULL,
        //    omitted NOT NULL without default, duplicate PK 90, intra-batch
        //    duplicate PK, or CHECK (n > 0) violation must all revert completely.
        // =====================================================================
        let autocommit_constraint_cases: &[(&str, &str, i16, &[&[u8]], bool, &str)] = &[
            (
                "good_then_not_null_same_packet",
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
                &[b"101\tgood_prefix\t10\n102\tbad_null\t\\N\n"],
                true,
                "23502",
            ),
            (
                "good_then_not_null_multi_packet",
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
                &[b"101\tgood_prefix\t10\n", b"102\tbad_null\t\\N\n"],
                true,
                "23502",
            ),
            (
                "omitted_not_null_pk_without_default",
                "COPY public.wire_copy_in_probe (v, n) FROM STDIN WITH (FORMAT text)",
                2,
                &[b"missing_pk\t10\n"],
                false,
                "23502",
            ),
            (
                "good_then_duplicate_pk_90",
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
                &[b"101\tgood_prefix\t10\n", b"90\tdup_s0\t20\n"],
                false,
                "23505",
            ),
            (
                "good_then_intra_batch_duplicate_pk",
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
                &[b"101\tfirst\t10\n", b"101\tsecond\t20\n"],
                false,
                "23505",
            ),
            (
                "good_then_check_zero",
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
                &[b"101\tgood_prefix\t10\n", b"102\tbad_check_zero\t0\n"],
                false,
                "23514",
            ),
            (
                "good_then_check_negative",
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
                &[b"101\tgood_prefix\t10\n", b"102\tbad_check_neg\t-5\n"],
                false,
                "23514",
            ),
            (
                "reordered_good_then_duplicate_pk_90",
                "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
                2,
                &[b"good_reordered\t101\n", b"dup_reordered\t90\n"],
                false,
                "23505",
            ),
        ];

        for (case_name, sql, cols, chunks, pipeline_tail, expected_state) in
            autocommit_constraint_cases
        {
            start_copy_in(&mut conn_a, sql, *cols);
            for chunk in *chunks {
                send(&mut conn_a, b'd', chunk);
            }
            if *pipeline_tail {
                send(&mut conn_a, b'd', b"199\tin_flight_tail\t9\n");
            }
            send(&mut conn_a, b'c', b"");
            let msgs = read_until_ready(&mut conn_a);
            assert_eq!(
                msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/2/{case_name}: expected [E, Z] with no C, got {msgs:?}"
            );
            assert_eq!(
                error_state(&msgs[0].1),
                Some(*expected_state),
                "{proto_label}/2/{case_name}: SQLSTATE mismatch ({msgs:?})"
            );
            assert_eq!(
                msgs[1].1, b"I",
                "{proto_label}/2/{case_name}: autocommit failure must end ReadyForQuery(I)"
            );
            assert_s0_everywhere(
                &mut conn_a,
                &mut conn_b,
                &mut conn_mysql,
                &format!("{proto_label}/2/{case_name}"),
            );
            assert_eq!(
                path_rows(&query_ok(&mut conn_a, "SELECT 1", b'I')),
                vec![vec![Some("1".into())]],
                "{proto_label}/2/{case_name}: connection A must remain healthy"
            );
        }

        // =====================================================================
        // 3. Secondary UNIQUE, nullable DEFAULT vs explicit NULL, FOREIGN KEY,
        //    GENERATED ALWAYS AS (...) STORED, and GENERATED ALWAYS AS IDENTITY.
        // =====================================================================
        query_ok(
            &mut conn_a,
            "CREATE TABLE public.copy05_uniq (id integer PRIMARY KEY, code text UNIQUE, v text DEFAULT 'def', n integer NOT NULL DEFAULT 7 CHECK (n > 0))",
            b'I',
        );
        query_ok(
            &mut conn_a,
            "INSERT INTO public.copy05_uniq VALUES (1, 'k1', 'seed', 7)",
            b'I',
        );
        // 3a. Omitting `v` and `n` gets 'def' and 7; multiple NULLs in UNIQUE `code` succeed.
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_uniq (code, id) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"\\N\t2\n\\N\t3\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 2\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        // Explicit `\N` in nullable column with DEFAULT `'def'` stores NULL (not `'def'`).
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_uniq (id, v) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"4\t\\N\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        let expected_uniq = vec![
            vec![
                Some("1".into()),
                Some("k1".into()),
                Some("seed".into()),
                Some("7".into()),
            ],
            vec![
                Some("2".into()),
                None,
                Some("def".into()),
                Some("7".into()),
            ],
            vec![
                Some("3".into()),
                None,
                Some("def".into()),
                Some("7".into()),
            ],
            vec![Some("4".into()), None, None, Some("7".into())],
        ];
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, code, v, n FROM public.copy05_uniq ORDER BY id",
                b'I',
            )),
            expected_uniq,
            "{proto_label}/3a_uniq_defaults"
        );
        // Good row then UNIQUE conflict (against existing 'k1' and intra-batch 'k2') -> 23505, zero partial writes.
        for (case_name, payload) in [
            ("dup_existing_unique", &b"10\tk_ok\n11\tk1\n"[..]),
            ("dup_intra_batch_unique", &b"10\tk2\n11\tk2\n"[..]),
        ] {
            start_copy_in(
                &mut conn_a,
                "COPY public.copy05_uniq (id, code) FROM STDIN WITH (FORMAT text)",
                2,
            );
            send(&mut conn_a, b'd', payload);
            send(&mut conn_a, b'c', b"");
            let msgs = read_until_ready(&mut conn_a);
            assert_eq!(msgs.iter().map(|m| m.0).collect::<Vec<_>>(), vec![b'E', b'Z']);
            assert_eq!(error_state(&msgs[0].1), Some("23505"), "{proto_label}/3a/{case_name}");
            assert_eq!(msgs[1].1, b"I");
            assert_eq!(
                path_rows(&query_ok(
                    &mut conn_b,
                    "SELECT id, code, v, n FROM public.copy05_uniq ORDER BY id",
                    b'I',
                )),
                expected_uniq,
                "{proto_label}/3a/{case_name}: no partial writes allowed"
            );
        }

        // 3b. FOREIGN KEY constraint (valid + NULL, violation rollback, and transactional visibility).
        query_ok(
            &mut conn_a,
            "CREATE TABLE public.copy05_fk_parent (id integer PRIMARY KEY, label text)",
            b'I',
        );
        query_ok(
            &mut conn_a,
            "INSERT INTO public.copy05_fk_parent VALUES (1, 'p1')",
            b'I',
        );
        query_ok(
            &mut conn_a,
            "CREATE TABLE public.copy05_fk_child (id integer PRIMARY KEY, pid integer REFERENCES public.copy05_fk_parent(id))",
            b'I',
        );
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_fk_child (id, pid) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"10\t1\n11\t\\N\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 2\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        // Good row followed by missing parent 999 -> 23503, zero partial writes.
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_fk_child (id, pid) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"20\t1\n21\t999\n");
        send(&mut conn_a, b'c', b"");
        let fk_fail = read_until_ready(&mut conn_a);
        assert_eq!(
            fk_fail.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z']
        );
        assert_eq!(
            error_state(&fk_fail[0].1),
            Some("23503"),
            "{proto_label}/3b_fk_fail"
        );
        assert_eq!(fk_fail[1].1, b"I");
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, pid FROM public.copy05_fk_child ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("10".into()), Some("1".into())],
                vec![Some("11".into()), None],
            ],
            "{proto_label}/3b_fk_fail: no partial child rows"
        );
        // Inside BEGIN: child COPY sees parent inserted in same transaction; B sees neither until COMMIT.
        query_ok(&mut conn_a, "BEGIN", b'T');
        query_ok(
            &mut conn_a,
            "INSERT INTO public.copy05_fk_parent VALUES (2, 'p2_in_tx')",
            b'T',
        );
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_fk_child (id, pid) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"30\t2\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"T".to_vec())]
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, pid FROM public.copy05_fk_child ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("10".into()), Some("1".into())],
                vec![Some("11".into()), None],
            ],
            "{proto_label}/3b_fk_tx_isolated"
        );
        query_ok(&mut conn_a, "COMMIT", b'I');
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, pid FROM public.copy05_fk_child ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("10".into()), Some("1".into())],
                vec![Some("11".into()), None],
                vec![Some("30".into()), Some("2".into())],
            ],
            "{proto_label}/3b_fk_tx_committed"
        );

        // 3c. GENERATED ALWAYS AS (a+1) STORED column behavior.
        query_ok(
            &mut conn_a,
            "CREATE TABLE public.copy05_gen (id integer PRIMARY KEY, a integer NOT NULL DEFAULT 7, b integer GENERATED ALWAYS AS (a+1) STORED)",
            b'I',
        );
        // Explicitly naming generated column rejects before G with 0A000.
        let gen_reject = query(
            &mut conn_a,
            "COPY public.copy05_gen (id, b) FROM STDIN WITH (FORMAT text)",
        );
        assert_eq!(
            gen_reject.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z'],
            "{proto_label}/3c_gen_reject_pre_g"
        );
        assert_eq!(error_state(&gen_reject[0].1), Some("0A000"));
        assert_eq!(gen_reject[1].1, b"I");
        // Omitting `a` and `b` gets DEFAULT 7 for `a` and generated 8 for `b`.
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_gen (id) FROM STDIN WITH (FORMAT text)",
            1,
        );
        send(&mut conn_a, b'd', b"1\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        // Default column list excludes generated column `b` (G has 2 columns: id, a).
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_gen FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"2\t20\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, a, b FROM public.copy05_gen ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("1".into()), Some("7".into()), Some("8".into())],
                vec![Some("2".into()), Some("20".into()), Some("21".into())],
            ],
            "{proto_label}/3c_generated_values"
        );

        // 3d. GENERATED ALWAYS AS IDENTITY: omitted allocates, explicit overrides,
        //     and failed COPY keeps table atomic while sequence progression is non-transactional.
        query_ok(
            &mut conn_a,
            "CREATE TABLE public.copy05_ident (id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10 MINVALUE 1 MAXVALUE 1000 CACHE 1) PRIMARY KEY, note text UNIQUE)",
            b'I',
        );
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_ident (note) FROM STDIN WITH (FORMAT text)",
            1,
        );
        send(&mut conn_a, b'd', b"seed\nsecond\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 2\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        // Explicit `id` in COPY overrides GENERATED ALWAYS (PG 18 COPY FROM semantics).
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_ident (id, note) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"50\texplicit\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        // Good row followed by duplicate `note` -> 23505, table rows unchanged, sequence advances non-transactionally.
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_ident (note) FROM STDIN WITH (FORMAT text)",
            1,
        );
        send(&mut conn_a, b'd', b"good_before_dup\nseed\n");
        send(&mut conn_a, b'c', b"");
        let ident_fail = read_until_ready(&mut conn_a);
        assert_eq!(
            ident_fail.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z']
        );
        assert_eq!(error_state(&ident_fail[0].1), Some("23505"));
        assert_eq!(ident_fail[1].1, b"I");
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, note FROM public.copy05_ident ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("10".into()), Some("seed".into())],
                vec![Some("11".into()), Some("second".into())],
                vec![Some("50".into()), Some("explicit".into())],
            ],
            "{proto_label}/3d_ident_atomic_table_rows"
        );
        start_copy_in(
            &mut conn_a,
            "COPY public.copy05_ident (note) FROM STDIN WITH (FORMAT text)",
            1,
        );
        send(&mut conn_a, b'd', b"after_fail\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())]
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, note FROM public.copy05_ident ORDER BY id",
                b'I',
            )),
            vec![
                vec![Some("10".into()), Some("seed".into())],
                vec![Some("11".into()), Some("second".into())],
                vec![Some("14".into()), Some("after_fail".into())],
                vec![Some("50".into()), Some("explicit".into())],
            ],
            "{proto_label}/3d_ident_sequence_non_transactional"
        );

        for drop_sql in [
            "DROP TABLE public.copy05_ident",
            "DROP TABLE public.copy05_gen",
            "DROP TABLE public.copy05_fk_child",
            "DROP TABLE public.copy05_fk_parent",
            "DROP TABLE public.copy05_uniq",
        ] {
            query_ok(&mut conn_a, drop_sql, b'I');
        }

        // =====================================================================
        // 4. Explicit transaction lifecycle: BEGIN -> COPY -> A visible / B not
        //    -> COMMIT makes B & A2 visible; ROLLBACK restores S0.
        // =====================================================================
        // 4a. BEGIN -> COPY succeeds (T) -> visible to A only -> COMMIT -> visible to B & A2 & MySQL.
        query_ok(&mut conn_a, "BEGIN", b'T');
        start_copy_in(
            &mut conn_a,
            "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"tx_commit_a\t11\ntx_commit_b\t12\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 2\0".to_vec()), (b'Z', b"T".to_vec())],
            "{proto_label}/4a_tx_copy_ready_T"
        );
        let expected_committed = vec![
            vec![
                Some("11".into()),
                Some("tx_commit_a".into()),
                Some("7".into()),
            ],
            vec![
                Some("12".into()),
                Some("tx_commit_b".into()),
                Some("7".into()),
            ],
            vec![Some("90".into()), Some("base".into()), Some("7".into())],
        ];
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_a,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'T',
            )),
            expected_committed,
            "{proto_label}/4a_A_sees_uncommitted_copy"
        );
        // B (fresh snapshot) must NOT see A's uncommitted COPY rows.
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            vec![vec![Some("90".into()), Some("base".into()), Some("7".into())]],
            "{proto_label}/4a_B_isolated_before_commit"
        );
        assert_eq!(
            mysql_query(
                &mut conn_mysql,
                "SELECT id, v, n FROM test.wire_copy_in_probe ORDER BY id",
            ),
            vec![vec![
                Some(b"90".to_vec()),
                Some(b"base".to_vec()),
                Some(b"7".to_vec()),
            ]],
            "{proto_label}/4a_MySQL_isolated_before_commit"
        );
        query_ok(&mut conn_a, "COMMIT", b'I');
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            expected_committed,
            "{proto_label}/4a_B_sees_after_commit"
        );
        let mut conn_a2 = connect_pg(version);
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_a2,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            expected_committed,
            "{proto_label}/4a_A2_sees_after_commit"
        );
        close_pg(conn_a2);
        assert_eq!(
            mysql_query(
                &mut conn_mysql,
                "SELECT id, v, n FROM test.wire_copy_in_probe ORDER BY id",
            ),
            vec![
                vec![
                    Some(b"11".to_vec()),
                    Some(b"tx_commit_a".to_vec()),
                    Some(b"7".to_vec()),
                ],
                vec![
                    Some(b"12".to_vec()),
                    Some(b"tx_commit_b".to_vec()),
                    Some(b"7".to_vec()),
                ],
                vec![
                    Some(b"90".to_vec()),
                    Some(b"base".to_vec()),
                    Some(b"7".to_vec()),
                ],
            ],
            "{proto_label}/4a_MySQL_sees_after_commit"
        );
        reset_to_s0(&mut conn_a);

        // 4b. BEGIN -> COPY succeeds (T) -> visible to A only -> ROLLBACK restores S0.
        query_ok(&mut conn_a, "BEGIN", b'T');
        start_copy_in(
            &mut conn_a,
            "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"tx_rollback_a\t21\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"T".to_vec())]
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_a,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'T',
            )),
            vec![
                vec![
                    Some("21".into()),
                    Some("tx_rollback_a".into()),
                    Some("7".into()),
                ],
                vec![Some("90".into()), Some("base".into()), Some("7".into())],
            ],
            "{proto_label}/4b_A_sees_before_rollback"
        );
        assert_eq!(
            path_rows(&query_ok(
                &mut conn_b,
                "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                b'I',
            )),
            vec![vec![Some("90".into()), Some("base".into()), Some("7".into())]],
            "{proto_label}/4b_B_isolated_before_rollback"
        );
        query_ok(&mut conn_a, "ROLLBACK", b'I');
        assert_s0_everywhere(
            &mut conn_a,
            &mut conn_b,
            &mut conn_mysql,
            &format!("{proto_label}/4b_after_rollback"),
        );

        // =====================================================================
        // 5. Explicit transaction failures: T -> E, blocked 25P02, ROLLBACK (and
        //    failed-COMMIT -> ROLLBACK) restores S0, then new COPY succeeds.
        // =====================================================================
        enum TxCopyFailureMode {
            NotNull,
            DuplicateS0,
            DuplicateInTx,
            CheckViolation,
            CopyFail,
        }
        for (case_name, mode, use_commit_to_rollback) in [
            ("tx_fail_not_null", TxCopyFailureMode::NotNull, false),
            ("tx_fail_dup_90", TxCopyFailureMode::DuplicateS0, false),
            ("tx_fail_dup_in_tx", TxCopyFailureMode::DuplicateInTx, false),
            ("tx_fail_check", TxCopyFailureMode::CheckViolation, false),
            ("tx_fail_copy_fail", TxCopyFailureMode::CopyFail, false),
            (
                "tx_fail_dup_90_end_with_commit",
                TxCopyFailureMode::DuplicateS0,
                true,
            ),
        ] {
            query_ok(&mut conn_a, "BEGIN", b'T');
            // Prior valid write inside the same BEGIN must also be rolled back on E -> ROLLBACK.
            query_ok(
                &mut conn_a,
                "INSERT INTO public.wire_copy_in_probe VALUES (31, 'prior_in_tx', 7)",
                b'T',
            );
            start_copy_in(
                &mut conn_a,
                "COPY public.wire_copy_in_probe (id, v, n) FROM STDIN WITH (FORMAT text)",
                3,
            );
            let expected_state = match mode {
                TxCopyFailureMode::NotNull => {
                    send(&mut conn_a, b'd', b"32\tgood_in_copy\t10\n");
                    send(&mut conn_a, b'd', b"33\tbad_null\t\\N\n");
                    send(&mut conn_a, b'd', b"34\tpipelined_tail\t10\n");
                    send(&mut conn_a, b'c', b"");
                    "23502"
                }
                TxCopyFailureMode::DuplicateS0 => {
                    send(&mut conn_a, b'd', b"32\tgood_in_copy\t10\n90\tdup_s0\t10\n");
                    send(&mut conn_a, b'c', b"");
                    "23505"
                }
                TxCopyFailureMode::DuplicateInTx => {
                    send(
                        &mut conn_a,
                        b'd',
                        b"32\tgood_in_copy\t10\n31\tdup_prior_tx\t10\n",
                    );
                    send(&mut conn_a, b'c', b"");
                    "23505"
                }
                TxCopyFailureMode::CheckViolation => {
                    send(
                        &mut conn_a,
                        b'd',
                        b"32\tgood_in_copy\t10\n33\tbad_check\t0\n",
                    );
                    send(&mut conn_a, b'c', b"");
                    "23514"
                }
                TxCopyFailureMode::CopyFail => {
                    send(&mut conn_a, b'd', b"32\tgood_in_copy\t10\n");
                    send(&mut conn_a, b'f', b"client abort inside tx\0");
                    "57014"
                }
            };
            let fail_msgs = read_until_ready(&mut conn_a);
            assert_eq!(
                fail_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5/{case_name}: expected [E, Z], got {fail_msgs:?}"
            );
            assert_eq!(
                error_state(&fail_msgs[0].1),
                Some(expected_state),
                "{proto_label}/5/{case_name}: SQLSTATE mismatch ({fail_msgs:?})"
            );
            assert_eq!(
                fail_msgs[1].1, b"E",
                "{proto_label}/5/{case_name}: failed COPY in BEGIN must transition T -> E"
            );

            // In E state, ordinary SELECT and subsequent COPY must reject with 25P02 before G.
            let blocked_select = query(&mut conn_a, "SELECT 1");
            assert_eq!(
                blocked_select.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z']
            );
            assert_eq!(error_state(&blocked_select[0].1), Some("25P02"));
            assert_eq!(blocked_select[1].1, b"E");

            let blocked_copy = query(
                &mut conn_a,
                "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
            );
            assert_eq!(
                blocked_copy.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5/{case_name}: COPY in E state must fail before G"
            );
            assert_eq!(error_state(&blocked_copy[0].1), Some("25P02"));
            assert_eq!(blocked_copy[1].1, b"E");

            // B sees only S0 while A is in E.
            assert_eq!(
                path_rows(&query_ok(
                    &mut conn_b,
                    "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                    b'I',
                )),
                vec![vec![Some("90".into()), Some("base".into()), Some("7".into())]],
                "{proto_label}/5/{case_name}: B must observe S0 while A is in E"
            );

            let end_msgs = query_ok(
                &mut conn_a,
                if use_commit_to_rollback {
                    "COMMIT"
                } else {
                    "ROLLBACK"
                },
                b'I',
            );
            assert_eq!(
                end_msgs[0],
                (b'C', b"ROLLBACK\0".to_vec()),
                "{proto_label}/5/{case_name}: ending aborted tx must report ROLLBACK"
            );
            assert_s0_everywhere(
                &mut conn_a,
                &mut conn_b,
                &mut conn_mysql,
                &format!("{proto_label}/5/{case_name}_after_rollback"),
            );

            // Immediately after ROLLBACK, a fresh COPY succeeds and commits cleanly.
            start_copy_in(
                &mut conn_a,
                "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
                2,
            );
            send(&mut conn_a, b'd', b"recovered_after_rollback\t40\n");
            send(&mut conn_a, b'c', b"");
            assert_eq!(
                read_until_ready(&mut conn_a),
                vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"I".to_vec())],
                "{proto_label}/5/{case_name}_recovered_copy"
            );
            assert_eq!(
                path_rows(&query_ok(
                    &mut conn_b,
                    "SELECT id, v, n FROM public.wire_copy_in_probe ORDER BY id",
                    b'I',
                )),
                vec![
                    vec![
                        Some("40".into()),
                        Some("recovered_after_rollback".into()),
                        Some("7".into()),
                    ],
                    vec![Some("90".into()), Some("base".into()), Some("7".into())],
                ],
                "{proto_label}/5/{case_name}_recovered_visible_on_B"
            );
            reset_to_s0(&mut conn_a);
        }

        // =====================================================================
        // 6. SAVEPOINT gate inside BEGIN after COPY stays 0A000 -> E -> ROLLBACK.
        // =====================================================================
        query_ok(&mut conn_a, "BEGIN", b'T');
        start_copy_in(
            &mut conn_a,
            "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
            2,
        );
        send(&mut conn_a, b'd', b"before_savepoint_gate\t41\n");
        send(&mut conn_a, b'c', b"");
        assert_eq!(
            read_until_ready(&mut conn_a),
            vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"T".to_vec())]
        );
        let sp_gate = query(&mut conn_a, "SAVEPOINT sp1");
        assert_eq!(
            sp_gate.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z']
        );
        assert_eq!(error_state(&sp_gate[0].1), Some("0A000"));
        assert_eq!(sp_gate[1].1, b"E");
        query_ok(&mut conn_a, "ROLLBACK", b'I');
        assert_s0_everywhere(
            &mut conn_a,
            &mut conn_b,
            &mut conn_mysql,
            &format!("{proto_label}/6_savepoint_gate_rollback"),
        );

        // =====================================================================
        // 7. Disconnect without COMMIT (post-COPY in BEGIN) and mid-stream EOF
        //    before CopyDone leave zero partial or uncommitted rows.
        // =====================================================================
        {
            let mut tx_drop = connect_pg(version);
            query_ok(&mut tx_drop, "BEGIN", b'T');
            start_copy_in(
                &mut tx_drop,
                "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
                2,
            );
            send(&mut tx_drop, b'd', b"uncommitted_disconnect\t51\n");
            send(&mut tx_drop, b'c', b"");
            assert_eq!(
                read_until_ready(&mut tx_drop),
                vec![(b'C', b"COPY 1\0".to_vec()), (b'Z', b"T".to_vec())]
            );
            close_pg(tx_drop);
        }
        {
            let mut mid_drop = connect_pg(version);
            start_copy_in(
                &mut mid_drop,
                "COPY public.wire_copy_in_probe (v, id) FROM STDIN WITH (FORMAT text)",
                2,
            );
            send(&mut mid_drop, b'd', b"midstream_eof_row\t52\n");
            // Drop socket without sending CopyDone.
            drop(mid_drop);
        }
        let mut conn_a2 = connect_pg(version);
        assert_s0_everywhere(
            &mut conn_a2,
            &mut conn_b,
            &mut conn_mysql,
            &format!("{proto_label}/7_after_disconnects"),
        );
        close_pg(conn_a2);

        close_pg(conn_a);
        close_pg(conn_b);
    }

    // =========================================================================
    // 8. Cleanup fixture outside transaction & verify resource counts reset.
    // =========================================================================
    let mut cleanup = connect_pg(196610);
    query_ok(&mut cleanup, "DROP TABLE public.wire_copy_in_probe", b'I');
    close_pg(cleanup);
    drop(conn_mysql);
    server.0.close();
    assert_eq!(pg_service.resource_counts(), (0, 0, 0));
    assert!(TcpStream::connect(pg_addr).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
}

#[test]
fn pg_copy_20() {
    use crate::pg_client_integration_test::{mysql_handshake, mysql_query};
    use crate::pg_copy::{encode_copy_out_response, install_copy_out_scan_barrier};
    use std::collections::BTreeMap;
    use std::thread;

    struct CopyOut20Driver;
    impl crate::server::ServerDriver for CopyOut20Driver {
        fn name(&self) -> &str {
            "tidb"
        }
    }
    struct CopyOut20Domain;
    impl crate::server::Domain for CopyOut20Domain {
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
        Arc::new(CopyOut20Driver),
    );
    server
        .set_connection_runtime(driver, Arc::new(CanonicalConnectionDomain::new(domain)))
        .unwrap();
    server.run(Arc::new(CopyOut20Domain)).unwrap();

    struct DualServerGuard(Arc<crate::server::Server>);
    impl Drop for DualServerGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let server = DualServerGuard(server);
    let pg_addr = server.0.postgres_listener_addr().unwrap();
    let mysql_addr = server.0.listener_addr().unwrap();
    let pg_service = server.0.postgres_service_for_test();

    fn connect_pg(addr: std::net::SocketAddr, version: u32) -> TcpStream {
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        sock.set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut startup = version.to_be_bytes().to_vec();
        startup.extend_from_slice(
            b"user\0root\0database\0test\0client_encoding\0UTF8\0TimeZone\0UTC\0DateStyle\0ISO, MDY\0\0",
        );
        sock.write_all(&((startup.len() + 4) as u32).to_be_bytes())
            .unwrap();
        sock.write_all(&startup).unwrap();
        assert_eq!(read(&mut sock).0, b'R');
        loop {
            let (tag, body) = read(&mut sock);
            if tag == b'Z' {
                assert_eq!(body, b"I");
                return sock;
            }
        }
    }

    fn close_pg(mut sock: TcpStream) {
        send(&mut sock, b'X', b"");
        let mut eof = [0u8; 1];
        assert_eq!(sock.read(&mut eof).unwrap(), 0);
    }

    #[track_caller]
    fn query_ok(sock: &mut TcpStream, sql: &str, expected_status: u8) -> Vec<(u8, Vec<u8>)> {
        let msgs = query(sock, sql);
        assert!(
            !msgs.iter().any(|m| m.0 == b'E'),
            "unexpected error for `{sql}`: {msgs:?}"
        );
        assert_eq!(
            msgs.last(),
            Some(&(b'Z', vec![expected_status])),
            "unexpected ReadyForQuery status for `{sql}`: {msgs:?}"
        );
        msgs
    }

    fn read_until_ready(sock: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        let mut msgs = Vec::new();
        loop {
            let msg = read(sock);
            let done = msg.0 == b'Z';
            msgs.push(msg);
            if done {
                return msgs;
            }
        }
    }

    fn bind_empty(sock: &mut TcpStream, portal: &str, stmt: &str) {
        let mut body = [portal.as_bytes(), b"\0", stmt.as_bytes(), b"\0"].concat();
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        send(sock, b'B', &body);
    }

    fn describe_portal(sock: &mut TcpStream, portal: &str) {
        let mut body = vec![b'P'];
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        send(sock, b'D', &body);
    }

    fn close_obj(sock: &mut TcpStream, kind: u8, name: &str) {
        let mut body = vec![kind];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        send(sock, b'C', &body);
    }

    fn seed_copy_in_text(sock: &mut TcpStream, sql: &str, payload: &[u8], expected_rows: u64) {
        send(sock, b'Q', &[sql.as_bytes(), b"\0"].concat());
        let (tag, _body) = read(sock);
        assert_eq!(tag, b'G', "expected CopyInResponse G for `{sql}`");
        send(sock, b'd', payload);
        send(sock, b'c', b"");
        let done = read_until_ready(sock);
        assert_eq!(
            done,
            vec![
                (b'C', format!("COPY {expected_rows}\0").into_bytes()),
                (b'Z', b"I".to_vec()),
            ],
            "seed COPY IN failed for `{sql}`"
        );
    }

    fn decode_text_copy_row(frame: &[u8]) -> (i32, Option<String>) {
        let line = frame
            .strip_suffix(b"\n")
            .expect("text COPY OUT d frame must end with LF");
        let tab = line
            .iter()
            .position(|&b| b == b'\t')
            .expect("text COPY OUT row must contain TAB separator");
        let id: i32 = std::str::from_utf8(&line[..tab])
            .unwrap()
            .parse()
            .unwrap();
        let val_bytes = &line[tab + 1..];
        if val_bytes == b"\\N" {
            return (id, None);
        }
        let mut out = Vec::with_capacity(val_bytes.len());
        let mut i = 0usize;
        while i < val_bytes.len() {
            if val_bytes[i] == b'\\' {
                i += 1;
                assert!(i < val_bytes.len(), "dangling escape in text COPY row");
                match val_bytes[i] {
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(0x0b),
                    b'\\' => out.push(b'\\'),
                    other => out.push(other),
                }
            } else {
                out.push(val_bytes[i]);
            }
            i += 1;
        }
        (id, Some(String::from_utf8(out).unwrap()))
    }

    fn decode_binary_copy_rows(frames: &[Vec<u8>]) -> BTreeMap<i32, Option<String>> {
        assert!(
            frames.len() >= 2,
            "binary COPY OUT must emit header and trailer d frames"
        );
        let mut expected_header = b"PGCOPY\n\xff\r\n\0".to_vec();
        expected_header.extend_from_slice(&0u32.to_be_bytes());
        expected_header.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(frames[0], expected_header, "binary COPY OUT header mismatch");
        assert_eq!(
            frames.last().unwrap().as_slice(),
            &(-1i16).to_be_bytes(),
            "binary COPY OUT trailer mismatch"
        );
        let mut map = BTreeMap::new();
        for frame in &frames[1..frames.len() - 1] {
            let cols = i16::from_be_bytes(frame[0..2].try_into().unwrap());
            assert_eq!(cols, 2, "binary COPY OUT row must have 2 fields");
            let id_len = i32::from_be_bytes(frame[2..6].try_into().unwrap());
            assert_eq!(id_len, 4, "int4 binary field length must be 4");
            let id = i32::from_be_bytes(frame[6..10].try_into().unwrap());
            let v_len = i32::from_be_bytes(frame[10..14].try_into().unwrap());
            let val = if v_len == -1 {
                assert_eq!(frame.len(), 14);
                None
            } else {
                let len = v_len as usize;
                assert_eq!(frame.len(), 14 + len);
                Some(String::from_utf8(frame[14..14 + len].to_vec()).unwrap())
            };
            assert!(map.insert(id, val).is_none(), "duplicate binary row id {id}");
        }
        map
    }

    #[track_caller]
    fn consume_copy_out_stream(
        sock: &mut TcpStream,
        binary: bool,
        ctx: &str,
    ) -> (Vec<Vec<u8>>, u64) {
        let (h_tag, h_body) = read(sock);
        assert_eq!(
            h_tag,
            b'H',
            "{ctx}: expected CopyOutResponse H, got `{}` ({:?})",
            h_tag as char,
            String::from_utf8_lossy(&h_body)
        );
        assert_eq!(
            h_body,
            encode_copy_out_response(2, binary).unwrap(),
            "{ctx}: CopyOutResponse H payload mismatch"
        );
        let mut frames = Vec::new();
        loop {
            let (tag, body) = read(sock);
            match tag {
                b'd' => frames.push(body),
                b'c' => {
                    assert!(body.is_empty(), "{ctx}: CopyDone c must be empty");
                    break;
                }
                other => panic!(
                    "{ctx}: unexpected tag `{}` ({other:#x}) during COPY OUT: {:?}",
                    other as char,
                    String::from_utf8_lossy(&body)
                ),
            }
        }
        let (c_tag, c_body) = read(sock);
        assert_eq!(c_tag, b'C', "{ctx}: expected CommandComplete C");
        let tag_str = std::str::from_utf8(&c_body)
            .unwrap()
            .trim_end_matches('\0');
        let copied: u64 = tag_str
            .strip_prefix("COPY ")
            .unwrap_or_else(|| panic!("{ctx}: unexpected CommandComplete `{tag_str}`"))
            .parse()
            .unwrap();
        (frames, copied)
    }

    #[track_caller]
    fn run_copy_out_text_simple(
        sock: &mut TcpStream,
        sql: &str,
        expected_status: u8,
        ctx: &str,
    ) -> (BTreeMap<i32, Option<String>>, u64) {
        send(sock, b'Q', &[sql.as_bytes(), b"\0"].concat());
        let (frames, copied) = consume_copy_out_stream(sock, false, ctx);
        let (z_tag, z_body) = read(sock);
        assert_eq!(z_tag, b'Z', "{ctx}: expected ReadyForQuery Z");
        assert_eq!(
            z_body,
            vec![expected_status],
            "{ctx}: ReadyForQuery status mismatch"
        );
        assert_eq!(copied as usize, frames.len(), "{ctx}: COPY count mismatch");
        let mut map = BTreeMap::new();
        for frame in &frames {
            let (id, val) = decode_text_copy_row(frame);
            assert!(map.insert(id, val).is_none(), "{ctx}: duplicate id {id}");
        }
        (map, copied)
    }

    #[track_caller]
    fn run_copy_out_binary_simple(
        sock: &mut TcpStream,
        sql: &str,
        expected_status: u8,
        ctx: &str,
    ) -> (BTreeMap<i32, Option<String>>, u64) {
        send(sock, b'Q', &[sql.as_bytes(), b"\0"].concat());
        let (frames, copied) = consume_copy_out_stream(sock, true, ctx);
        let (z_tag, z_body) = read(sock);
        assert_eq!(z_tag, b'Z', "{ctx}: expected ReadyForQuery Z");
        assert_eq!(
            z_body,
            vec![expected_status],
            "{ctx}: ReadyForQuery status mismatch"
        );
        let map = decode_binary_copy_rows(&frames);
        assert_eq!(copied as usize, map.len(), "{ctx}: binary COPY count mismatch");
        (map, copied)
    }

    #[track_caller]
    fn run_copy_out_text_extended(
        sock: &mut TcpStream,
        sql: &str,
        expected_status: u8,
        ctx: &str,
    ) -> (BTreeMap<i32, Option<String>>, u64) {
        parse(sock, "", sql, &[]);
        bind_empty(sock, "", "");
        describe_portal(sock, "");
        execute(sock, "");
        send(sock, b'S', &[]);
        assert_eq!(read(sock), (b'1', vec![]), "{ctx}: expected ParseComplete");
        assert_eq!(read(sock), (b'2', vec![]), "{ctx}: expected BindComplete");
        assert_eq!(read(sock), (b'n', vec![]), "{ctx}: expected NoData");
        let (frames, copied) = consume_copy_out_stream(sock, false, ctx);
        let (z_tag, z_body) = read(sock);
        assert_eq!(z_tag, b'Z', "{ctx}: expected ReadyForQuery Z");
        assert_eq!(
            z_body,
            vec![expected_status],
            "{ctx}: ReadyForQuery status mismatch"
        );
        assert_eq!(copied as usize, frames.len(), "{ctx}: COPY count mismatch");
        let mut map = BTreeMap::new();
        for frame in &frames {
            let (id, val) = decode_text_copy_row(frame);
            assert!(map.insert(id, val).is_none(), "{ctx}: duplicate id {id}");
        }
        (map, copied)
    }

    #[track_caller]
    fn select_probe_map(
        sock: &mut TcpStream,
        table: &str,
        expected_status: u8,
    ) -> BTreeMap<i32, Option<String>> {
        let msgs = query_ok(
            sock,
            &format!("SELECT id, v FROM public.{table} ORDER BY id"),
            expected_status,
        );
        let mut map = BTreeMap::new();
        for row in path_rows(&msgs) {
            let id: i32 = row[0].as_ref().unwrap().parse().unwrap();
            map.insert(id, row[1].clone());
        }
        map
    }

    fn expected_s0() -> BTreeMap<i32, Option<String>> {
        BTreeMap::from([
            (1, None),
            (2, Some(String::new())),
            (3, Some("é".to_owned())),
            (4, Some("a\tb,\"c\\d\re\nf".to_owned())),
            (5, Some("\\N".to_owned())),
        ])
    }

    fn expected_snap_base() -> BTreeMap<i32, Option<String>> {
        (1..=130)
            .map(|id| (id, Some(format!("row_{id:03}"))))
            .collect()
    }

    fn reset_probe_to_s0(sock: &mut TcpStream) {
        query_ok(sock, "DELETE FROM public.wire_copy_out_probe", b'I');
        seed_copy_in_text(
            sock,
            "COPY public.wire_copy_out_probe (id, v) FROM STDIN WITH (FORMAT text)",
            b"1\t\\N\n2\t\n3\t\xc3\xa9\n4\ta\\tb,\"c\\\\d\\re\\nf\n5\t\\\\N\n",
            5,
        );
    }

    fn reset_snap_to_base(sock: &mut TcpStream) {
        query_ok(sock, "DELETE FROM public.wire_copy_out_snap", b'I');
        let mut payload = Vec::new();
        for id in 1..=130 {
            payload.extend_from_slice(format!("{id}\trow_{id:03}\n").as_bytes());
        }
        seed_copy_in_text(
            sock,
            "COPY public.wire_copy_out_snap (id, v) FROM STDIN WITH (FORMAT text)",
            &payload,
            130,
        );
    }

    let mut conn_mysql = TcpStream::connect(mysql_addr).unwrap();
    conn_mysql
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    mysql_handshake(&mut conn_mysql);

    // Create fixtures outside transaction and seed real baseline rows.
    {
        let mut setup = connect_pg(pg_addr, 196610);
        query_ok(
            &mut setup,
            "CREATE TABLE public.wire_copy_out_probe (id integer PRIMARY KEY, v text)",
            b'I',
        );
        query_ok(
            &mut setup,
            "CREATE TABLE public.wire_copy_out_snap (id integer PRIMARY KEY, v text)",
            b'I',
        );
        reset_probe_to_s0(&mut setup);
        reset_snap_to_base(&mut setup);
        close_pg(setup);
    }

    for (proto_label, version) in [("proto_3_0", 196608u32), ("proto_3_2", 196610u32)] {
        let mut conn_a = connect_pg(pg_addr, version);
        let mut conn_b = connect_pg(pg_addr, version);

        // Baseline S0 verified on PG A, PG B, and MySQL.
        let s0 = expected_s0();
        assert_eq!(
            select_probe_map(&mut conn_a, "wire_copy_out_probe", b'I'),
            s0,
            "{proto_label}/init_A_s0"
        );
        assert_eq!(
            select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
            s0,
            "{proto_label}/init_B_s0"
        );
        assert_eq!(
            mysql_query(
                &mut conn_mysql,
                "SELECT id, v FROM test.wire_copy_out_probe ORDER BY id",
            )
            .len(),
            5,
            "{proto_label}/init_MySQL_s0_count"
        );

        // =====================================================================
        // 1. Explicit BEGIN: A UPDATE/INSERT/DELETE -> A's COPY OUT (table &
        //    SELECT, Simple & Extended, text/CSV/binary) exports own new values
        //    with Z=T; B's fresh SELECT & COPY OUT still observe S0;
        //    ROLLBACK restores S0, COMMIT publishes to B, A2, and MySQL.
        // =====================================================================
        for (end_cmd, commit) in [("ROLLBACK", false), ("COMMIT", true)] {
            reset_probe_to_s0(&mut conn_a);
            query_ok(&mut conn_a, "BEGIN", b'T');
            query_ok(
                &mut conn_a,
                "UPDATE public.wire_copy_out_probe SET v = 'a_uncommitted_v2' WHERE id = 2",
                b'T',
            );
            query_ok(
                &mut conn_a,
                "INSERT INTO public.wire_copy_out_probe VALUES (6, 'a_new_row')",
                b'T',
            );
            query_ok(
                &mut conn_a,
                "DELETE FROM public.wire_copy_out_probe WHERE id = 5",
                b'T',
            );

            let mut expected_a = s0.clone();
            expected_a.insert(2, Some("a_uncommitted_v2".to_owned()));
            expected_a.insert(6, Some("a_new_row".to_owned()));
            expected_a.remove(&5);

            // A exports own uncommitted writes across Table (text, binary, Extended)
            // and Query (text, Extended); Z remains T throughout!
            let (rows_tbl_q, cnt) = run_copy_out_text_simple(
                &mut conn_a,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/1_{end_cmd}/A_table_simple_text"),
            );
            assert_eq!(cnt, 5);
            assert_eq!(rows_tbl_q, expected_a);

            let (rows_tbl_bin, cnt) = run_copy_out_binary_simple(
                &mut conn_a,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT binary)",
                b'T',
                &format!("{proto_label}/1_{end_cmd}/A_table_simple_binary"),
            );
            assert_eq!(cnt, 5);
            assert_eq!(rows_tbl_bin, expected_a);

            let (rows_tbl_ext, cnt) = run_copy_out_text_extended(
                &mut conn_a,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/1_{end_cmd}/A_table_extended_text"),
            );
            assert_eq!(cnt, 5);
            assert_eq!(rows_tbl_ext, expected_a);

            let (rows_qry_q, cnt) = run_copy_out_text_simple(
                &mut conn_a,
                "COPY (SELECT id, v FROM public.wire_copy_out_probe ORDER BY id) TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/1_{end_cmd}/A_query_simple_text"),
            );
            assert_eq!(cnt, 5);
            assert_eq!(rows_qry_q, expected_a);

            let (rows_qry_ext, cnt) = run_copy_out_text_extended(
                &mut conn_a,
                "COPY (SELECT id, v FROM public.wire_copy_out_probe ORDER BY id) TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/1_{end_cmd}/A_query_extended_text"),
            );
            assert_eq!(cnt, 5);
            assert_eq!(rows_qry_ext, expected_a);

            // B (fresh snapshot) must STILL observe S0 via both SELECT and COPY OUT!
            assert_eq!(
                select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
                s0,
                "{proto_label}/1_{end_cmd}/B_select_still_s0_before_end"
            );
            let (rows_b_before, cnt_b) = run_copy_out_text_simple(
                &mut conn_b,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                b'I',
                &format!("{proto_label}/1_{end_cmd}/B_copy_still_s0_before_end"),
            );
            assert_eq!(cnt_b, 5);
            assert_eq!(rows_b_before, s0);

            // End A's transaction with ROLLBACK or COMMIT (Z -> I).
            query_ok(&mut conn_a, end_cmd, b'I');

            let expected_after = if commit { &expected_a } else { &s0 };
            let (rows_a_after, _) = run_copy_out_text_simple(
                &mut conn_a,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                b'I',
                &format!("{proto_label}/1_{end_cmd}/A_after_end"),
            );
            assert_eq!(&rows_a_after, expected_after);

            let (rows_b_after, _) = run_copy_out_text_simple(
                &mut conn_b,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                b'I',
                &format!("{proto_label}/1_{end_cmd}/B_after_end"),
            );
            assert_eq!(&rows_b_after, expected_after);

            let mut conn_a2 = connect_pg(pg_addr, version);
            let (rows_a2_after, _) = run_copy_out_text_simple(
                &mut conn_a2,
                "COPY (SELECT id, v FROM public.wire_copy_out_probe ORDER BY id) TO STDOUT WITH (FORMAT text)",
                b'I',
                &format!("{proto_label}/1_{end_cmd}/A2_after_end"),
            );
            assert_eq!(&rows_a2_after, expected_after);
            close_pg(conn_a2);

            let mysql_rows = mysql_query(
                &mut conn_mysql,
                "SELECT id, v FROM test.wire_copy_out_probe ORDER BY id",
            );
            let expected_v2 = if commit {
                Some(b"a_uncommitted_v2".to_vec())
            } else {
                Some(Vec::new())
            };
            assert_eq!(
                mysql_rows[1][1], expected_v2,
                "{proto_label}/1_{end_cmd}/MySQL_after_end"
            );
        }
        reset_probe_to_s0(&mut conn_a);

        // =====================================================================
        // 2. Controlled multi-batch scan barrier (130 rows = 3 KV batches of
        //    64 + 64 + 2; ZERO sleep): B commits mid-scan; in-progress COPY OUT
        //    stays on its pinned statement snapshot; next statement refreshes
        //    according to autocommit vs READ COMMITTED vs REPEATABLE READ /
        //    SERIALIZABLE!
        // =====================================================================

        // 2a. Autocommit Table COPY OUT + Query COPY OUT with scan barrier.
        for (is_query, copy_sql, expected_pause_rows, target_table) in [
            (
                false,
                "COPY public.wire_copy_out_snap TO STDOUT WITH (FORMAT text)",
                64u64,
                Some("wire_copy_out_snap"),
            ),
            (
                true,
                "COPY (SELECT id, v FROM public.wire_copy_out_snap ORDER BY id) TO STDOUT WITH (FORMAT text)",
                130u64,
                None,
            ),
        ] {
            reset_snap_to_base(&mut conn_a);
            let base_snap = expected_snap_base();
            let (_barrier_guard, entered_rx, release_tx) =
                install_copy_out_scan_barrier(target_table, 1);

            let (in_progress_rows, in_progress_cnt) = thread::scope(|s| {
                let handle = s.spawn(|| {
                    run_copy_out_text_simple(
                        &mut conn_a,
                        copy_sql,
                        b'I',
                        &format!("{proto_label}/2a_autocommit_barrier/query={is_query}"),
                    )
                });
                let release_on_drop = release_tx;
                let paused_rows = entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("autocommit COPY OUT scan barrier must trigger after batch 1");
                assert_eq!(
                    paused_rows, expected_pause_rows,
                    "{proto_label}/2a_autocommit_barrier/query={is_query}: unexpected pause count"
                );
                // While A's real scan is paused before batch 2, B commits changes
                // affecting rows in batches 2 & 3 (id=100, 110, 131).
                query_ok(
                    &mut conn_b,
                    "UPDATE public.wire_copy_out_snap SET v = 'b_mid_auto_upd' WHERE id = 100",
                    b'I',
                );
                query_ok(
                    &mut conn_b,
                    "DELETE FROM public.wire_copy_out_snap WHERE id = 110",
                    b'I',
                );
                query_ok(
                    &mut conn_b,
                    "INSERT INTO public.wire_copy_out_snap VALUES (131, 'b_mid_auto_ins')",
                    b'I',
                );
                // Confirm B's commit is already visible to B before resuming A.
                let b_seen = select_probe_map(&mut conn_b, "wire_copy_out_snap", b'I');
                assert_eq!(b_seen.get(&100), Some(&Some("b_mid_auto_upd".to_owned())));
                assert!(!b_seen.contains_key(&110));
                assert_eq!(b_seen.get(&131), Some(&Some("b_mid_auto_ins".to_owned())));

                let _ = release_on_drop.send(());
                drop(release_on_drop);
                handle.join().unwrap()
            });

            // In-progress COPY OUT MUST NOT leak B's mid-scan commit into batches 2/3!
            assert_eq!(
                in_progress_cnt, 130,
                "{proto_label}/2a_autocommit_barrier/query={is_query}: count must stay 130"
            );
            assert_eq!(
                in_progress_rows, base_snap,
                "{proto_label}/2a_autocommit_barrier/query={is_query}: mid-scan commit leaked!"
            );

            // Next autocommit statement refreshes to new statement snapshot -> sees B's commit!
            let mut expected_after_b = base_snap.clone();
            expected_after_b.insert(100, Some("b_mid_auto_upd".to_owned()));
            expected_after_b.remove(&110);
            expected_after_b.insert(131, Some("b_mid_auto_ins".to_owned()));

            let (next_rows, next_cnt) = run_copy_out_text_simple(
                &mut conn_a,
                copy_sql,
                b'I',
                &format!("{proto_label}/2a_autocommit_next/query={is_query}"),
            );
            assert_eq!(next_cnt, 130);
            assert_eq!(
                next_rows, expected_after_b,
                "{proto_label}/2a_autocommit_next/query={is_query}: next statement must see B"
            );
        }

        // 2b. READ COMMITTED (`BEGIN ISOLATION LEVEL READ COMMITTED`):
        //     - A owns uncommitted UPDATE (id=5) and DELETE (id=6) inside BEGIN;
        //     - B commits pre-statement UPDATE (id=10) & INSERT (id=132) BEFORE A's COPY OUT;
        //     - A pauses at scan barrier after batch 1 (64 rows);
        //     - B commits mid-scan UPDATE (id=100), DELETE (id=110), INSERT (id=133);
        //     - In-progress COPY OUT sees A's own writes + B's pre-statement commit,
        //       and MUST NOT leak B's mid-scan commit;
        //     - Next statement inside SAME READ COMMITTED BEGIN refreshes statement
        //       snapshot and DOES see B's mid-scan commit while STILL seeing A's own writes!
        {
            reset_snap_to_base(&mut conn_a);
            let base_snap = expected_snap_base();

            query_ok(&mut conn_a, "BEGIN ISOLATION LEVEL READ COMMITTED", b'T');
            query_ok(
                &mut conn_a,
                "UPDATE public.wire_copy_out_snap SET v = 'a_rc_own_upd' WHERE id = 5",
                b'T',
            );
            query_ok(
                &mut conn_a,
                "DELETE FROM public.wire_copy_out_snap WHERE id = 6",
                b'T',
            );

            // B commits pre-statement writes BEFORE A begins COPY OUT.
            query_ok(
                &mut conn_b,
                "UPDATE public.wire_copy_out_snap SET v = 'b_rc_pre_upd' WHERE id = 10",
                b'I',
            );
            query_ok(
                &mut conn_b,
                "INSERT INTO public.wire_copy_out_snap VALUES (132, 'b_rc_pre_ins')",
                b'I',
            );

            let (_barrier_guard, entered_rx, release_tx) =
                install_copy_out_scan_barrier(Some("wire_copy_out_snap"), 1);

            let (rc_in_progress, rc_cnt) = thread::scope(|s| {
                let handle = s.spawn(|| {
                    run_copy_out_text_simple(
                        &mut conn_a,
                        "COPY public.wire_copy_out_snap TO STDOUT WITH (FORMAT text)",
                        b'T',
                        &format!("{proto_label}/2b_rc_barrier_in_progress"),
                    )
                });
                let release_on_drop = release_tx;
                let paused_rows = entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("RC COPY OUT scan barrier must trigger after batch 1");
                assert_eq!(paused_rows, 64, "{proto_label}/2b_rc_barrier: paused at 64");

                // While A is paused mid-scan, B commits changes in batches 2 & 3!
                query_ok(
                    &mut conn_b,
                    "UPDATE public.wire_copy_out_snap SET v = 'b_rc_mid_upd' WHERE id = 100",
                    b'I',
                );
                query_ok(
                    &mut conn_b,
                    "DELETE FROM public.wire_copy_out_snap WHERE id = 110",
                    b'I',
                );
                query_ok(
                    &mut conn_b,
                    "INSERT INTO public.wire_copy_out_snap VALUES (133, 'b_rc_mid_ins')",
                    b'I',
                );

                let _ = release_on_drop.send(());
                drop(release_on_drop);
                handle.join().unwrap()
            });

            // Expected for the in-progress RC COPY OUT:
            //   base + A's own writes (5 updated, 6 deleted)
            //        + B's PRE-statement commit (10 updated, 132 inserted)
            //        - NONE of B's MID-SCAN commit (100 old, 110 present, 133 absent)!
            let mut expected_rc_first = base_snap.clone();
            expected_rc_first.insert(5, Some("a_rc_own_upd".to_owned()));
            expected_rc_first.remove(&6);
            expected_rc_first.insert(10, Some("b_rc_pre_upd".to_owned()));
            expected_rc_first.insert(132, Some("b_rc_pre_ins".to_owned()));

            assert_eq!(rc_cnt, expected_rc_first.len() as u64);
            assert_eq!(
                rc_in_progress, expected_rc_first,
                "{proto_label}/2b_rc_barrier: RC statement snapshot mismatch"
            );

            // Next statement inside SAME READ COMMITTED transaction refreshes snapshot:
            // now sees B's mid-scan commit AND still sees A's uncommitted writes!
            let mut expected_rc_next = expected_rc_first.clone();
            expected_rc_next.insert(100, Some("b_rc_mid_upd".to_owned()));
            expected_rc_next.remove(&110);
            expected_rc_next.insert(133, Some("b_rc_mid_ins".to_owned()));

            let (rc_next_tbl, rc_next_cnt) = run_copy_out_text_extended(
                &mut conn_a,
                "COPY public.wire_copy_out_snap TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/2b_rc_next_table_extended"),
            );
            assert_eq!(rc_next_cnt, expected_rc_next.len() as u64);
            assert_eq!(
                rc_next_tbl, expected_rc_next,
                "{proto_label}/2b_rc_next_table_extended: must refresh statement snapshot"
            );

            let (rc_next_qry, rc_next_qry_cnt) = run_copy_out_text_simple(
                &mut conn_a,
                "COPY (SELECT id, v FROM public.wire_copy_out_snap ORDER BY id) TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/2b_rc_next_query_simple"),
            );
            assert_eq!(rc_next_qry_cnt, expected_rc_next.len() as u64);
            assert_eq!(
                rc_next_qry, expected_rc_next,
                "{proto_label}/2b_rc_next_query_simple: must refresh statement snapshot"
            );

            // B still does NOT see A's uncommitted writes (id=5 old, id=6 present).
            let b_during_rc = select_probe_map(&mut conn_b, "wire_copy_out_snap", b'I');
            assert_eq!(b_during_rc.get(&5), Some(&Some("row_005".to_owned())));
            assert_eq!(b_during_rc.get(&6), Some(&Some("row_006".to_owned())));

            query_ok(&mut conn_a, "ROLLBACK", b'I');
            // After A rolls back, A sees B's committed changes and none of A's rolled-back writes.
            let a_after_rb = select_probe_map(&mut conn_a, "wire_copy_out_snap", b'I');
            assert_eq!(a_after_rb, b_during_rc, "{proto_label}/2b_rc_after_rollback");
        }

        // 2c. REPEATABLE READ and SERIALIZABLE transaction snapshots:
        //     - B commits during A's scan barrier;
        //     - A's in-progress COPY OUT AND A's subsequent COPY OUT / SELECT
        //       inside the SAME transaction STILL do NOT see B's commit;
        //     - After A ends the transaction, A sees B's commit!
        for begin_sql in [
            "BEGIN ISOLATION LEVEL REPEATABLE READ",
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
        ] {
            reset_snap_to_base(&mut conn_a);
            let base_snap = expected_snap_base();

            query_ok(&mut conn_a, begin_sql, b'T');
            query_ok(
                &mut conn_a,
                "UPDATE public.wire_copy_out_snap SET v = 'a_rr_own_upd' WHERE id = 5",
                b'T',
            );

            let mut expected_rr = base_snap.clone();
            expected_rr.insert(5, Some("a_rr_own_upd".to_owned()));

            let (_barrier_guard, entered_rx, release_tx) =
                install_copy_out_scan_barrier(Some("wire_copy_out_snap"), 1);

            let (rr_in_progress, rr_cnt) = thread::scope(|s| {
                let handle = s.spawn(|| {
                    run_copy_out_text_simple(
                        &mut conn_a,
                        "COPY public.wire_copy_out_snap TO STDOUT WITH (FORMAT text)",
                        b'T',
                        &format!("{proto_label}/2c_rr_barrier/{begin_sql}"),
                    )
                });
                let release_on_drop = release_tx;
                let paused_rows = entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("RR/SER COPY OUT scan barrier must trigger after batch 1");
                assert_eq!(paused_rows, 64);

                query_ok(
                    &mut conn_b,
                    "UPDATE public.wire_copy_out_snap SET v = 'b_rr_mid_upd' WHERE id = 100",
                    b'I',
                );
                query_ok(
                    &mut conn_b,
                    "DELETE FROM public.wire_copy_out_snap WHERE id = 110",
                    b'I',
                );
                query_ok(
                    &mut conn_b,
                    "INSERT INTO public.wire_copy_out_snap VALUES (134, 'b_rr_mid_ins')",
                    b'I',
                );

                let _ = release_on_drop.send(());
                drop(release_on_drop);
                handle.join().unwrap()
            });

            assert_eq!(rr_cnt, 130);
            assert_eq!(
                rr_in_progress, expected_rr,
                "{proto_label}/2c_rr_barrier/{begin_sql}: in-progress snapshot leaked B"
            );

            // Second statement inside the SAME RR/SERIALIZABLE transaction MUST
            // STILL see the pinned transaction snapshot (no B changes!).
            let (rr_second_tbl, _) = run_copy_out_text_extended(
                &mut conn_a,
                "COPY public.wire_copy_out_snap TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/2c_rr_second_tbl/{begin_sql}"),
            );
            assert_eq!(
                rr_second_tbl, expected_rr,
                "{proto_label}/2c_rr_second_tbl/{begin_sql}: tx snapshot must not advance"
            );

            let (rr_second_qry, _) = run_copy_out_text_simple(
                &mut conn_a,
                "COPY (SELECT id, v FROM public.wire_copy_out_snap ORDER BY id) TO STDOUT WITH (FORMAT text)",
                b'T',
                &format!("{proto_label}/2c_rr_second_qry/{begin_sql}"),
            );
            assert_eq!(
                rr_second_qry, expected_rr,
                "{proto_label}/2c_rr_second_qry/{begin_sql}: query tx snapshot must not advance"
            );

            query_ok(&mut conn_a, "ROLLBACK", b'I');

            // After ROLLBACK, new statement sees B's committed changes.
            let after_rr = select_probe_map(&mut conn_a, "wire_copy_out_snap", b'I');
            assert_eq!(after_rr.get(&5), Some(&Some("row_005".to_owned())));
            assert_eq!(after_rr.get(&100), Some(&Some("b_rr_mid_upd".to_owned())));
            assert!(!after_rr.contains_key(&110));
            assert_eq!(after_rr.get(&134), Some(&Some("b_rr_mid_ins".to_owned())));
        }

        // =====================================================================
        // 3. BEGIN READ ONLY: allows COPY OUT (table & query, Simple & Extended,
        //    text/binary) while rejecting COPY IN (and DML) with SQLSTATE 25006
        //    before G, transitioning T -> E, and recovering cleanly on ROLLBACK.
        // =====================================================================
        reset_probe_to_s0(&mut conn_a);
        // 3a. Simple Q path: BEGIN READ ONLY.
        query_ok(&mut conn_a, "BEGIN READ ONLY", b'T');
        let (ro_tbl, cnt) = run_copy_out_text_simple(
            &mut conn_a,
            "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
            b'T',
            &format!("{proto_label}/3a_ro_table_text"),
        );
        assert_eq!(cnt, 5);
        assert_eq!(ro_tbl, s0);

        let (ro_bin, cnt) = run_copy_out_binary_simple(
            &mut conn_a,
            "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT binary)",
            b'T',
            &format!("{proto_label}/3a_ro_table_binary"),
        );
        assert_eq!(cnt, 5);
        assert_eq!(ro_bin, s0);

        let (ro_qry, cnt) = run_copy_out_text_simple(
            &mut conn_a,
            "COPY (SELECT id, v FROM public.wire_copy_out_probe ORDER BY id) TO STDOUT WITH (FORMAT text)",
            b'T',
            &format!("{proto_label}/3a_ro_query_text"),
        );
        assert_eq!(cnt, 5);
        assert_eq!(ro_qry, s0);

        // COPY FROM STDIN inside BEGIN READ ONLY must reject with 25006 BEFORE G -> E!
        let ro_copy_in = query(
            &mut conn_a,
            "COPY public.wire_copy_out_probe (id, v) FROM STDIN WITH (FORMAT text)",
        );
        assert_eq!(
            ro_copy_in.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z'],
            "{proto_label}/3a_ro_copy_in_no_G: {ro_copy_in:?}"
        );
        assert_eq!(
            error_state(&ro_copy_in[0].1),
            Some("25006"),
            "{proto_label}/3a_ro_copy_in_25006"
        );
        assert_eq!(ro_copy_in[1].1, b"E", "{proto_label}/3a_ro_copy_in_E");
        query_ok(&mut conn_a, "ROLLBACK", b'I');

        // 3b. Extended P/B/D/E/S path: BEGIN ISOLATION LEVEL READ COMMITTED, READ ONLY.
        parse(
            &mut conn_a,
            "s_ro_begin",
            "BEGIN ISOLATION LEVEL READ COMMITTED, READ ONLY",
            &[],
        );
        bind_empty(&mut conn_a, "p_ro_begin", "s_ro_begin");
        execute(&mut conn_a, "p_ro_begin");
        send(&mut conn_a, b'S', &[]);
        assert_eq!(read(&mut conn_a), (b'1', vec![]));
        assert_eq!(read(&mut conn_a), (b'2', vec![]));
        assert_eq!(read(&mut conn_a), (b'C', b"BEGIN\0".to_vec()));
        assert_eq!(read(&mut conn_a), (b'Z', b"T".to_vec()));

        let (ro_ext_out, cnt) = run_copy_out_text_extended(
            &mut conn_a,
            "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
            b'T',
            &format!("{proto_label}/3b_ro_extended_copy_out"),
        );
        assert_eq!(cnt, 5);
        assert_eq!(ro_ext_out, s0);

        // Extended COPY FROM STDIN: Parse/Bind/Describe succeed, Execute rejects 25006 before G!
        parse(
            &mut conn_a,
            "s_ro_in",
            "COPY public.wire_copy_out_probe (id, v) FROM STDIN WITH (FORMAT text)",
            &[],
        );
        bind_empty(&mut conn_a, "p_ro_in", "s_ro_in");
        describe_portal(&mut conn_a, "p_ro_in");
        execute(&mut conn_a, "p_ro_in");
        send(&mut conn_a, b'S', &[]);
        assert_eq!(read(&mut conn_a), (b'1', vec![]));
        assert_eq!(read(&mut conn_a), (b'2', vec![]));
        assert_eq!(read(&mut conn_a), (b'n', vec![]));
        let (err_tag, err_body) = read(&mut conn_a);
        assert_eq!(err_tag, b'E', "{proto_label}/3b_ro_ext_copy_in_no_G");
        assert_eq!(
            error_state(&err_body),
            Some("25006"),
            "{proto_label}/3b_ro_ext_copy_in_25006"
        );
        assert_eq!(read(&mut conn_a), (b'Z', b"E".to_vec()));
        query_ok(&mut conn_a, "ROLLBACK", b'I');

        // After ROLLBACK, read-only flag is cleared and COPY FROM STDIN succeeds again.
        seed_copy_in_text(
            &mut conn_a,
            "COPY public.wire_copy_out_probe (id, v) FROM STDIN WITH (FORMAT text)",
            b"77\tafter_ro_recovery\n",
            1,
        );
        assert_eq!(
            select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I').get(&77),
            Some(&Some("after_ro_recovery".to_owned())),
            "{proto_label}/3b_after_ro_recovery_visible"
        );
        close_obj(&mut conn_a, b'S', "s_ro_begin");
        close_obj(&mut conn_a, b'S', "s_ro_in");
        send(&mut conn_a, b'S', &[]);
        assert_eq!(read(&mut conn_a), (b'3', vec![]));
        assert_eq!(read(&mut conn_a), (b'3', vec![]));
        assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
        reset_probe_to_s0(&mut conn_a);

        // =====================================================================
        // 4. Extended portal snapshot timing (Execute vs Parse/Bind/Describe)
        //    AND Extended implicit sync segment commit timing (c/C != commit).
        // =====================================================================

        // 4a. Autocommit (and READ COMMITTED): Parse + Bind + Describe BEFORE B commits,
        //     then Execute AFTER B commits -> MUST see B's commit (snapshot at Execute!).
        for (label, sql) in [
            (
                "4a_table",
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
            ),
            (
                "4a_query",
                "COPY (SELECT id, v FROM public.wire_copy_out_probe ORDER BY id) TO STDOUT WITH (FORMAT text)",
            ),
        ] {
            reset_probe_to_s0(&mut conn_a);
            parse(&mut conn_a, "s_timing", sql, &[]);
            bind_empty(&mut conn_a, "p_timing", "s_timing");
            describe_portal(&mut conn_a, "p_timing");
            send(&mut conn_a, b'H', &[]); // Flush without Sync so portal stays alive!
            assert_eq!(read(&mut conn_a), (b'1', vec![]));
            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            assert_eq!(read(&mut conn_a), (b'n', vec![]));

            // B commits AFTER Parse/Bind/Describe and BEFORE Execute!
            query_ok(
                &mut conn_b,
                "UPDATE public.wire_copy_out_probe SET v = 'b_between_describe_and_exec' WHERE id = 2",
                b'I',
            );

            execute(&mut conn_a, "p_timing");
            send(&mut conn_a, b'S', &[]);
            let (frames, copied) =
                consume_copy_out_stream(&mut conn_a, false, &format!("{proto_label}/{label}"));
            assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
            assert_eq!(copied, 5);
            let mut map = BTreeMap::new();
            for frame in &frames {
                let (id, val) = decode_text_copy_row(frame);
                map.insert(id, val);
            }
            assert_eq!(
                map.get(&2),
                Some(&Some("b_between_describe_and_exec".to_owned())),
                "{proto_label}/{label}: snapshot must be taken at Execute, not Parse/Describe"
            );
            close_obj(&mut conn_a, b'S', "s_timing");
            send(&mut conn_a, b'S', &[]);
            assert_eq!(read(&mut conn_a), (b'3', vec![]));
            assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
        }

        // 4b. REPEATABLE READ: BEGIN -> Parse/Bind/Describe -> B commits -> Execute ->
        //     MUST stay on the BEGIN transaction snapshot (NOT see B's commit).
        reset_probe_to_s0(&mut conn_a);
        query_ok(&mut conn_a, "BEGIN ISOLATION LEVEL REPEATABLE READ", b'T');
        parse(
            &mut conn_a,
            "s_rr_timing",
            "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
            &[],
        );
        bind_empty(&mut conn_a, "p_rr_timing", "s_rr_timing");
        describe_portal(&mut conn_a, "p_rr_timing");
        send(&mut conn_a, b'H', &[]);
        assert_eq!(read(&mut conn_a), (b'1', vec![]));
        assert_eq!(read(&mut conn_a), (b'2', vec![]));
        assert_eq!(read(&mut conn_a), (b'n', vec![]));

        query_ok(
            &mut conn_b,
            "UPDATE public.wire_copy_out_probe SET v = 'b_during_rr_portal' WHERE id = 2",
            b'I',
        );

        execute(&mut conn_a, "p_rr_timing");
        send(&mut conn_a, b'S', &[]);
        let (frames, copied) =
            consume_copy_out_stream(&mut conn_a, false, &format!("{proto_label}/4b_rr_portal"));
        assert_eq!(read(&mut conn_a), (b'Z', b"T".to_vec()));
        assert_eq!(copied, 5);
        let mut map = BTreeMap::new();
        for frame in &frames {
            let (id, val) = decode_text_copy_row(frame);
            map.insert(id, val);
        }
        assert_eq!(
            map.get(&2),
            Some(&Some(String::new())),
            "{proto_label}/4b_rr_portal: RR Execute must still see BEGIN snapshot"
        );
        query_ok(&mut conn_a, "ROLLBACK", b'I');
        close_obj(&mut conn_a, b'S', "s_rr_timing");
        send(&mut conn_a, b'S', &[]);
        assert_eq!(read(&mut conn_a), (b'3', vec![]));
        assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));

        // 4c. Extended implicit sync segment without BEGIN: c/C is NOT a commit proof!
        //     Pipeline: UPDATE + COPY OUT + Flush (NO Sync yet) -> A receives c and
        //     COPY 5 showing the updated row, while B STILL observes S0!
        //     - Subcase fail-before-Sync: SELECT 1/0 + Sync rolls back -> B still S0!
        //     - Subcase clean Sync: Sync commits -> NOW B observes the updated row!
        for fail_before_sync in [true, false] {
            reset_probe_to_s0(&mut conn_a);
            parse(
                &mut conn_a,
                "s_imp_upd",
                "UPDATE public.wire_copy_out_probe SET v = 'ext_imp_v2' WHERE id = 2",
                &[],
            );
            bind_empty(&mut conn_a, "p_imp_upd", "s_imp_upd");
            execute(&mut conn_a, "p_imp_upd");
            parse(
                &mut conn_a,
                "s_imp_out",
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                &[],
            );
            bind_empty(&mut conn_a, "p_imp_out", "s_imp_out");
            execute(&mut conn_a, "p_imp_out");
            send(&mut conn_a, b'H', &[]); // Flush BEFORE Sync!

            assert_eq!(read(&mut conn_a), (b'1', vec![]));
            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            assert_eq!(read(&mut conn_a), (b'C', b"UPDATE 1\0".to_vec()));
            assert_eq!(read(&mut conn_a), (b'1', vec![]));
            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            let (frames, copied) = consume_copy_out_stream(
                &mut conn_a,
                false,
                &format!("{proto_label}/4c_imp_sync/fail={fail_before_sync}"),
            );
            assert_eq!(copied, 5);
            let mut map = BTreeMap::new();
            for frame in &frames {
                let (id, val) = decode_text_copy_row(frame);
                map.insert(id, val);
            }
            assert_eq!(
                map.get(&2),
                Some(&Some("ext_imp_v2".to_owned())),
                "{proto_label}/4c_imp_sync/fail={fail_before_sync}: A sees own implicit write"
            );

            // Even after receiving c and C: COPY 5, Sync has NOT arrived yet -> B STILL sees S0!
            assert_eq!(
                select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
                s0,
                "{proto_label}/4c_imp_sync/fail={fail_before_sync}: c/C must NOT commit before Sync"
            );

            if fail_before_sync {
                parse(&mut conn_a, "s_imp_bad", "SELECT 1/0", &[]);
                bind_empty(&mut conn_a, "p_imp_bad", "s_imp_bad");
                execute(&mut conn_a, "p_imp_bad");
                send(&mut conn_a, b'S', &[]);
                let tail = read_until_ready(&mut conn_a);
                assert!(
                    tail.iter().any(|m| m.0 == b'E'),
                    "{proto_label}/4c_imp_sync_fail: expected ErrorResponse"
                );
                assert_eq!(
                    tail.last(),
                    Some(&(b'Z', b"I".to_vec())),
                    "{proto_label}/4c_imp_sync_fail: failed implicit tx must roll back to I"
                );
                assert_eq!(
                    select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
                    s0,
                    "{proto_label}/4c_imp_sync_fail: B must STILL see S0 after Sync rollback"
                );
                close_obj(&mut conn_a, b'S', "s_imp_bad");
            } else {
                send(&mut conn_a, b'S', &[]);
                assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
                let mut expected_committed = s0.clone();
                expected_committed.insert(2, Some("ext_imp_v2".to_owned()));
                assert_eq!(
                    select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
                    expected_committed,
                    "{proto_label}/4c_imp_sync_commit: B must see write after Sync"
                );
            }
            close_obj(&mut conn_a, b'S', "s_imp_upd");
            close_obj(&mut conn_a, b'S', "s_imp_out");
            send(&mut conn_a, b'S', &[]);
            let close_tail = read_until_ready(&mut conn_a);
            assert_eq!(close_tail.last(), Some(&(b'Z', b"I".to_vec())));
        }

        // =====================================================================
        // 5. Aborted transaction gating (T -> E -> 25P02) for COPY OUT:
        //    - Failure in BEGIN transitions T -> E;
        //    - Simple table COPY OUT, Simple query COPY OUT, Extended Parse of
        //      COPY OUT, and Execute of a pre-bound COPY OUT portal ALL reject
        //      with 25P02 before H and keep Z=E;
        //    - Prior UPDATE rolls back on ROLLBACK (and on COMMIT->ROLLBACK),
        //      B sees S0 throughout, and fresh COPY OUT succeeds after recovery!
        // =====================================================================
        for (case_name, trigger_sql, expected_trigger_state, end_with_commit) in [
            (
                "missing_table_pre_h",
                "COPY public.no_such_copy20_tbl TO STDOUT WITH (FORMAT text)",
                "42P01",
                false,
            ),
            (
                "query_div_zero_pre_h",
                "COPY (SELECT 1/0) TO STDOUT WITH (FORMAT text)",
                "22012",
                true,
            ),
        ] {
            reset_probe_to_s0(&mut conn_a);
            query_ok(&mut conn_a, "BEGIN", b'T');
            query_ok(
                &mut conn_a,
                "UPDATE public.wire_copy_out_probe SET v = 'prior_before_abort' WHERE id = 2",
                b'T',
            );
            // Prepare and bind a COPY OUT portal while still in T so we can test
            // Execute-time 25P02 gating on a pre-bound portal after entering E!
            parse(
                &mut conn_a,
                "s_prebound_out",
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                &[],
            );
            bind_empty(&mut conn_a, "p_prebound_out", "s_prebound_out");
            send(&mut conn_a, b'S', &[]);
            assert_eq!(read(&mut conn_a), (b'1', vec![]));
            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            assert_eq!(read(&mut conn_a), (b'Z', b"T".to_vec()));

            // Trigger T -> E.
            let fail = query(&mut conn_a, trigger_sql);
            assert_eq!(
                fail.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5_{case_name}/trigger_no_H"
            );
            assert_eq!(
                error_state(&fail[0].1),
                Some(expected_trigger_state),
                "{proto_label}/5_{case_name}/trigger_state"
            );
            assert_eq!(fail[1].1, b"E", "{proto_label}/5_{case_name}/entered_E");

            // Simple table COPY OUT in E -> 25P02 before H, stays E.
            let blk_tbl = query(
                &mut conn_a,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
            );
            assert_eq!(
                blk_tbl.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5_{case_name}/simple_table_25P02_no_H"
            );
            assert_eq!(error_state(&blk_tbl[0].1), Some("25P02"));
            assert_eq!(blk_tbl[1].1, b"E");

            // Simple query COPY OUT in E -> 25P02 before H, stays E.
            let blk_qry = query(
                &mut conn_a,
                "COPY (SELECT id, v FROM public.wire_copy_out_probe ORDER BY id) TO STDOUT WITH (FORMAT text)",
            );
            assert_eq!(
                blk_qry.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5_{case_name}/simple_query_25P02_no_H"
            );
            assert_eq!(error_state(&blk_qry[0].1), Some("25P02"));
            assert_eq!(blk_qry[1].1, b"E");

            // Extended Parse of COPY OUT in E -> 25P02 before H, stays E.
            parse(
                &mut conn_a,
                "s_in_e",
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                &[],
            );
            bind_empty(&mut conn_a, "p_in_e", "s_in_e");
            execute(&mut conn_a, "p_in_e");
            send(&mut conn_a, b'S', &[]);
            let blk_ext_parse = read_until_ready(&mut conn_a);
            assert_eq!(
                blk_ext_parse.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5_{case_name}/ext_parse_25P02"
            );
            assert_eq!(error_state(&blk_ext_parse[0].1), Some("25P02"));
            assert_eq!(blk_ext_parse[1].1, b"E");

            // Execute of pre-bound COPY OUT portal in E -> 25P02 before H, stays E.
            execute(&mut conn_a, "p_prebound_out");
            send(&mut conn_a, b'S', &[]);
            let blk_prebound = read_until_ready(&mut conn_a);
            assert_eq!(
                blk_prebound.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/5_{case_name}/ext_prebound_25P02_no_H"
            );
            assert_eq!(error_state(&blk_prebound[0].1), Some("25P02"));
            assert_eq!(blk_prebound[1].1, b"E");

            // B sees only S0 while A is in E.
            assert_eq!(
                select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
                s0,
                "{proto_label}/5_{case_name}/B_s0_while_A_in_E"
            );

            // End aborted tx: COMMIT must also report ROLLBACK and restore S0!
            let end_msgs = query_ok(
                &mut conn_a,
                if end_with_commit { "COMMIT" } else { "ROLLBACK" },
                b'I',
            );
            assert_eq!(
                end_msgs[0],
                (b'C', b"ROLLBACK\0".to_vec()),
                "{proto_label}/5_{case_name}/end_aborted_reports_ROLLBACK"
            );
            assert_eq!(
                select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
                s0,
                "{proto_label}/5_{case_name}/B_s0_after_rollback"
            );

            // Fresh COPY OUT succeeds cleanly immediately after recovery.
            let (rec_rows, rec_cnt) = run_copy_out_text_simple(
                &mut conn_a,
                "COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)",
                b'I',
                &format!("{proto_label}/5_{case_name}/recovered_copy_out"),
            );
            assert_eq!(rec_cnt, 5);
            assert_eq!(rec_rows, s0);

            close_obj(&mut conn_a, b'S', "s_prebound_out");
            send(&mut conn_a, b'S', &[]);
            assert_eq!(read(&mut conn_a), (b'3', vec![]));
            assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
        }

        // =====================================================================
        // 6. Multi-statement Simple Q:
        //    - Explicit `BEGIN; UPDATE; COPY TO STDOUT` ends with Z=T and B=S0;
        //    - Implicit `UPDATE; COPY TO STDOUT; SELECT 1/0` rolls back UPDATE
        //      despite COPY OUT emitting c/C, ending with Z=I and B=S0!
        // =====================================================================
        reset_probe_to_s0(&mut conn_a);
        send(
            &mut conn_a,
            b'Q',
            b"BEGIN; UPDATE public.wire_copy_out_probe SET v = 'multi_tx_v2' WHERE id = 2; COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text)\0",
        );
        assert_eq!(read(&mut conn_a), (b'C', b"BEGIN\0".to_vec()));
        assert_eq!(read(&mut conn_a), (b'C', b"UPDATE 1\0".to_vec()));
        let (multi_frames, multi_cnt) = consume_copy_out_stream(
            &mut conn_a,
            false,
            &format!("{proto_label}/6a_multi_explicit"),
        );
        assert_eq!(read(&mut conn_a), (b'Z', b"T".to_vec()));
        assert_eq!(multi_cnt, 5);
        let mut multi_map = BTreeMap::new();
        for f in &multi_frames {
            let (id, val) = decode_text_copy_row(f);
            multi_map.insert(id, val);
        }
        assert_eq!(multi_map.get(&2), Some(&Some("multi_tx_v2".to_owned())));
        assert_eq!(
            select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
            s0,
            "{proto_label}/6a_B_still_s0_before_rollback"
        );
        query_ok(&mut conn_a, "ROLLBACK", b'I');

        // Multi-statement implicit block failure after COPY OUT c/C rolls back UPDATE.
        send(
            &mut conn_a,
            b'Q',
            b"UPDATE public.wire_copy_out_probe SET v = 'multi_imp_v2' WHERE id = 2; COPY public.wire_copy_out_probe TO STDOUT WITH (FORMAT text); SELECT 1/0\0",
        );
        assert_eq!(read(&mut conn_a), (b'C', b"UPDATE 1\0".to_vec()));
        let (_imp_frames, imp_cnt) = consume_copy_out_stream(
            &mut conn_a,
            false,
            &format!("{proto_label}/6b_multi_implicit_fail"),
        );
        assert_eq!(imp_cnt, 5);
        let (err_tag, err_body) = read(&mut conn_a);
        assert_eq!(err_tag, b'E');
        assert_eq!(error_state(&err_body), Some("22012"));
        assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
        assert_eq!(
            select_probe_map(&mut conn_b, "wire_copy_out_probe", b'I'),
            s0,
            "{proto_label}/6b_B_still_s0_after_implicit_rollback"
        );

        close_pg(conn_a);
        close_pg(conn_b);
    }

    // =========================================================================
    // 7. Cleanup fixtures outside transaction & verify resource counts reset.
    // =========================================================================
    let mut cleanup = connect_pg(pg_addr, 196610);
    query_ok(&mut cleanup, "DROP TABLE public.wire_copy_out_probe", b'I');
    query_ok(&mut cleanup, "DROP TABLE public.wire_copy_out_snap", b'I');
    close_pg(cleanup);
    drop(conn_mysql);
    server.0.close();
    assert_eq!(pg_service.resource_counts(), (0, 0, 0));
    assert!(TcpStream::connect(pg_addr).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
}

#[test]
fn pg_lifecycle_09() {
    use crate::conn::ConnectionDomain;
    use crate::pg_client_integration_test::{mysql_handshake, mysql_query};
    use crate::pg_conn::PgLifecycleResourceSnapshot;
    use crate::pg_protocol::{PROTOCOL_VERSION, PROTOCOL_VERSION_30};
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::thread;
    use std::time::Instant;

    const TABLE: &str = "pg_lifecycle_09_probe";
    const IO_TIMEOUT: Duration = Duration::from_secs(10);
    const CONVERGENCE_TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_PREPARED_QUOTA: usize = 3;

    struct Lifecycle09Driver;
    impl crate::server::ServerDriver for Lifecycle09Driver {
        fn name(&self) -> &str {
            "tidb"
        }
    }
    struct Lifecycle09Domain;
    impl crate::server::Domain for Lifecycle09Domain {
        fn server_id(&self) -> u64 {
            1
        }
        fn start_timestamp(&self) -> i64 {
            1
        }
    }

    struct ObservedConnectionDomain {
        inner: Arc<CanonicalConnectionDomain>,
        allocated: Mutex<HashSet<u64>>,
    }
    impl ObservedConnectionDomain {
        fn new(inner: Arc<CanonicalConnectionDomain>) -> Self {
            Self {
                inner,
                allocated: Mutex::new(HashSet::new()),
            }
        }
        fn allocated_count(&self) -> usize {
            self.allocated.lock().unwrap().len()
        }
    }
    impl ConnectionDomain for ObservedConnectionDomain {
        fn next_connection_id(&self) -> u64 {
            let id = self.inner.next_connection_id();
            assert!(
                self.allocated.lock().unwrap().insert(id),
                "duplicate live connection id {id}"
            );
            id
        }
        fn release_connection_id(&self, connection_id: u64) {
            self.inner.release_connection_id(connection_id);
            assert!(
                self.allocated.lock().unwrap().remove(&connection_id),
                "double-released or unknown connection id {connection_id}"
            );
        }
    }

    struct DualServerGuard(Arc<crate::server::Server>);
    impl Drop for DualServerGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    fn error_severity(body: &[u8]) -> Option<&str> {
        body.split(|byte| *byte == 0)
            .find_map(|field| field.strip_prefix(b"S"))
            .and_then(|sev| std::str::from_utf8(sev).ok())
    }

    fn connect_pg_with_key(
        addr: std::net::SocketAddr,
        version: u32,
    ) -> (TcpStream, u32, Vec<u8>) {
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        sock.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut startup = version.to_be_bytes().to_vec();
        startup.extend_from_slice(
            b"user\0root\0database\0test\0client_encoding\0UTF8\0TimeZone\0UTC\0DateStyle\0ISO, MDY\0\0",
        );
        sock.write_all(&((startup.len() + 4) as u32).to_be_bytes())
            .unwrap();
        sock.write_all(&startup).unwrap();
        sock.flush().unwrap();
        assert_eq!(read(&mut sock).0, b'R', "expected AuthenticationOk");
        let mut key_body = None;
        loop {
            let (tag, body) = read(&mut sock);
            match tag {
                b'S' => {}
                b'K' => {
                    assert!(key_body.is_none(), "duplicate BackendKeyData");
                    key_body = Some(body);
                }
                b'Z' => {
                    assert_eq!(body, b"I", "new PG connection must start in Idle (I)");
                    break;
                }
                other => panic!("unexpected startup tag `{}`", other as char),
            }
        }
        let key_body = key_body.expect("missing BackendKeyData");
        let expected_len = if version == PROTOCOL_VERSION_30 { 8 } else { 36 };
        assert_eq!(
            key_body.len(),
            expected_len,
            "unexpected BackendKeyData length for version {version:#x}"
        );
        let pid = u32::from_be_bytes(key_body[..4].try_into().unwrap());
        (sock, pid, key_body[4..].to_vec())
    }

    #[track_caller]
    fn terminate_and_expect_eof(mut sock: TcpStream, label: &str) {
        send(&mut sock, b'X', b"");
        let mut buf = [0u8; 64];
        match sock.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!(
                "{label}: Terminate must return immediate EOF without response frames, got {n} bytes: {:?}",
                &buf[..n]
            ),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                ) => {}
            Err(err) => panic!("{label}: unexpected read error after Terminate: {err}"),
        }
        drop(sock);
    }

    #[track_caller]
    fn query_ok(
        sock: &mut TcpStream,
        sql: &str,
        expected_status: u8,
        label: &str,
    ) -> Vec<(u8, Vec<u8>)> {
        let msgs = query(sock, sql);
        assert!(
            !msgs.iter().any(|m| m.0 == b'E'),
            "{label}: unexpected error for `{sql}`: {msgs:?}"
        );
        assert_eq!(
            msgs.last(),
            Some(&(b'Z', vec![expected_status])),
            "{label}: unexpected ReadyForQuery status for `{sql}`: {msgs:?}"
        );
        msgs
    }

    fn read_until_ready(sock: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        let mut msgs = Vec::new();
        loop {
            let msg = read(sock);
            let done = msg.0 == b'Z';
            msgs.push(msg);
            if done {
                return msgs;
            }
        }
    }

    fn bind_empty(sock: &mut TcpStream, portal: &str, stmt: &str) {
        let mut body = [portal.as_bytes(), b"\0", stmt.as_bytes(), b"\0"].concat();
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        send(sock, b'B', &body);
    }

    fn describe_obj(sock: &mut TcpStream, kind: u8, name: &str) {
        let mut body = vec![kind];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        send(sock, b'D', &body);
    }

    fn execute_limit(sock: &mut TcpStream, portal: &str, max_rows: u32) {
        let mut body = [portal.as_bytes(), b"\0"].concat();
        body.extend_from_slice(&max_rows.to_be_bytes());
        send(sock, b'E', &body);
    }

    fn close_obj(sock: &mut TcpStream, kind: u8, name: &str) {
        let mut body = vec![kind];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        send(sock, b'C', &body);
    }

    fn decode_data_row_text(body: &[u8]) -> Vec<Option<String>> {
        let cols = u16::from_be_bytes(body[..2].try_into().unwrap()) as usize;
        let mut pos = 2usize;
        let mut values = Vec::with_capacity(cols);
        for _ in 0..cols {
            let len = i32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
            pos += 4;
            if len == -1 {
                values.push(None);
            } else {
                let end = pos + len as usize;
                values.push(Some(
                    std::str::from_utf8(&body[pos..end]).unwrap().to_owned(),
                ));
                pos = end;
            }
        }
        assert_eq!(pos, body.len(), "trailing bytes in DataRow");
        values
    }

    #[track_caller]
    fn assert_probe_row_desc(body: &[u8], label: &str) {
        let col_count = u16::from_be_bytes(body[..2].try_into().unwrap());
        assert_eq!(col_count, 3, "{label}: expected 3 columns");
        let mut cursor = 2usize;
        let mut meta = Vec::with_capacity(3);
        for _ in 0..3 {
            let nul = body[cursor..]
                .iter()
                .position(|&b| b == 0)
                .expect("missing NUL in RowDescription")
                + cursor;
            let name = std::str::from_utf8(&body[cursor..nul]).unwrap().to_owned();
            let type_oid = u32::from_be_bytes(body[nul + 7..nul + 11].try_into().unwrap());
            let format = i16::from_be_bytes(body[nul + 17..nul + 19].try_into().unwrap());
            meta.push((name, type_oid, format));
            cursor = nul + 19;
        }
        assert_eq!(
            cursor,
            body.len(),
            "{label}: trailing bytes in RowDescription"
        );
        assert_eq!(
            meta,
            vec![
                ("id".to_owned(), 23u32, 0i16),
                ("v".to_owned(), 23u32, 0i16),
                ("note".to_owned(), 25u32, 0i16),
            ],
            "{label}: RowDescription column/OID/format mismatch"
        );
    }

    fn s0_rows_with_v1(v1: i32) -> Vec<Vec<Option<String>>> {
        vec![
            vec![
                Some("1".to_owned()),
                Some(v1.to_string()),
                Some("alpha".to_owned()),
            ],
            vec![Some("2".to_owned()), Some("20".to_owned()), None],
            vec![
                Some("3".to_owned()),
                Some("30".to_owned()),
                Some(String::new()),
            ],
            vec![
                Some("4".to_owned()),
                Some("40".to_owned()),
                Some("é".to_owned()),
            ],
        ]
    }

    fn s0_mysql_rows() -> Vec<Vec<Option<Vec<u8>>>> {
        vec![
            vec![
                Some(b"1".to_vec()),
                Some(b"10".to_vec()),
                Some(b"alpha".to_vec()),
            ],
            vec![Some(b"2".to_vec()), Some(b"20".to_vec()), None],
            vec![Some(b"3".to_vec()), Some(b"30".to_vec()), Some(Vec::new())],
            vec![
                Some(b"4".to_vec()),
                Some(b"40".to_vec()),
                Some("é".as_bytes().to_vec()),
            ],
        ]
    }

    #[track_caller]
    fn assert_pg_rows_exact(
        sock: &mut TcpStream,
        expected: &[Vec<Option<String>>],
        expected_tx: u8,
        label: &str,
    ) {
        let sql = format!("SELECT id, v, note FROM public.{TABLE} ORDER BY id");
        let msgs = query_ok(sock, &sql, expected_tx, label);
        let row_desc = msgs
            .iter()
            .find(|m| m.0 == b'T')
            .expect("missing RowDescription");
        assert_probe_row_desc(&row_desc.1, label);
        assert_eq!(
            path_rows(&msgs),
            expected,
            "{label}: PG row values/NULL mismatch"
        );
        let complete = msgs
            .iter()
            .find(|m| m.0 == b'C')
            .expect("missing CommandComplete");
        assert_eq!(
            complete.1,
            format!("SELECT {}\0", expected.len()).into_bytes(),
            "{label}: CommandComplete mismatch"
        );
    }

    #[track_caller]
    fn assert_mysql_s0(conn_mysql: &mut TcpStream, label: &str) {
        let rows = mysql_query(
            conn_mysql,
            &format!("SELECT id, v, note FROM test.{TABLE} ORDER BY id"),
        );
        assert_eq!(rows, s0_mysql_rows(), "{label}: MySQL read mismatch");
    }

    #[track_caller]
    fn wait_pg_converged(
        pg_service: &PgService,
        observed_ids: &ObservedConnectionDomain,
        expected_pg_conns: usize,
        expected_total_ids: usize,
        label: &str,
    ) -> PgLifecycleResourceSnapshot {
        let deadline = Instant::now() + CONVERGENCE_TIMEOUT;
        loop {
            let snap = pg_service.lifecycle_resource_snapshot();
            let total_ids = observed_ids.allocated_count();
            if snap.active == expected_pg_conns
                && snap.sockets == expected_pg_conns
                && snap.workers == expected_pg_conns
                && snap.open_contexts == expected_pg_conns
                && snap.allocated_connection_ids == expected_pg_conns
                && snap.objects.active_statements == 0
                && snap.objects.active_retired_statements == 0
                && snap.objects.active_portals == 0
                && snap.objects.active_streaming_portals == 0
                && snap.objects.active_statement_bytes == 0
                && snap.objects.active_portal_cached_bytes == 0
                && total_ids == expected_total_ids
            {
                return snap;
            }
            if Instant::now() >= deadline {
                panic!(
                    "{label}: resources did not converge within {:?}; pg_snap={snap:?}, total_ids={total_ids} (expected pg={expected_pg_conns}, total_ids={expected_total_ids})",
                    CONVERGENCE_TIMEOUT
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[track_caller]
    fn active_xid_lock(sock: &mut TcpStream, label: &str) -> Option<String> {
        let msgs = query_ok(
            sock,
            "SELECT transactionid FROM pg_catalog.pg_locks ORDER BY transactionid LIMIT 1",
            b'I',
            label,
        );
        path_rows(&msgs)
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
            .flatten()
    }

    // -------------------------------------------------------------------------
    // Dual-listener setup: shared canonical Domain (pessimistic mode + global
    // prepared statement quota = 3) with observed ConnectionDomain and MySQL +
    // PostgreSQL listeners.
    // -------------------------------------------------------------------------
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    domain.set_global_txn_mode("pessimistic");
    let probe_session = astersql_session::runtime::ConcreteSession::new(domain.clone());
    probe_session
        .execute(&format!(
            "SET @@global.max_prepared_stmt_count = {MAX_PREPARED_QUOTA}"
        ))
        .unwrap();

    let driver = Arc::new(ConcreteSessionDriver::new_for_test(
        domain.clone(),
        BootstrapAuthMode::InsecureRootOnly,
    ));
    let observed_ids = Arc::new(ObservedConnectionDomain::new(Arc::new(
        CanonicalConnectionDomain::new(domain.clone()),
    )));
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
        Arc::new(Lifecycle09Driver),
    );
    server
        .set_connection_runtime(driver, observed_ids.clone())
        .unwrap();
    server.run(Arc::new(Lifecycle09Domain)).unwrap();

    let server = DualServerGuard(server);
    let pg_addr = server.0.postgres_listener_addr().unwrap();
    let mysql_addr = server.0.listener_addr().unwrap();
    let pg_service = server.0.postgres_service_for_test();

    // Initial resource baseline must be strictly zero.
    let initial_snap = wait_pg_converged(&pg_service, &observed_ids, 0, 0, "initial_baseline");
    assert_eq!(initial_snap.peak_open_contexts, 0);
    assert_eq!(initial_snap.peak_allocated_connection_ids, 0);
    assert_eq!(initial_snap.objects.peak_statements, 0);
    assert_eq!(initial_snap.objects.peak_portals, 0);

    // Pre-existing MySQL connection kept open across all PG lifecycle rounds.
    let mut conn_mysql = TcpStream::connect(mysql_addr).unwrap();
    conn_mysql.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    conn_mysql.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    mysql_handshake(&mut conn_mysql);
    assert_eq!(
        mysql_query(&mut conn_mysql, "SELECT 1"),
        vec![vec![Some(b"1".to_vec())]]
    );
    wait_pg_converged(&pg_service, &observed_ids, 0, 1, "after_mysql_connect");

    // Seed real baseline S0 outside transaction.
    let s0 = s0_rows_with_v1(10);
    {
        let (mut setup, _, _) = connect_pg_with_key(pg_addr, PROTOCOL_VERSION);
        query_ok(
            &mut setup,
            &format!("CREATE TABLE public.{TABLE} (id INT PRIMARY KEY, v INT NOT NULL, note TEXT)"),
            b'I',
            "setup_create",
        );
        query_ok(
            &mut setup,
            &format!(
                "INSERT INTO public.{TABLE} VALUES (1, 10, 'alpha'), (2, 20, NULL), (3, 30, ''), (4, 40, 'é')"
            ),
            b'I',
            "setup_insert_s0",
        );
        assert_pg_rows_exact(&mut setup, &s0, b'I', "setup_verify_pg_s0");
        assert_mysql_s0(&mut conn_mysql, "setup_verify_mysql_s0");
        terminate_and_expect_eof(setup, "setup_terminate");
    }
    wait_pg_converged(&pg_service, &observed_ids, 0, 1, "post_setup_baseline");

    let select_sql = format!("SELECT id, v, note FROM public.{TABLE} ORDER BY id");
    let update_param_sql = format!("UPDATE public.{TABLE} SET v = $1 WHERE id = $2");
    let srf_sql = "SELECT g.v AS v FROM generate_series(1::int4, 4::int4) g(v)";

    for (proto_label, version) in [
        ("proto_3_0", PROTOCOL_VERSION_30),
        ("proto_3_2", PROTOCOL_VERSION),
    ] {
        // Persistent PG observer B for this protocol version.
        let (mut conn_b, _pid_b, _secret_b) = connect_pg_with_key(pg_addr, version);
        wait_pg_converged(
            &pg_service,
            &observed_ids,
            1,
            2,
            &format!("{proto_label}/b_connected"),
        );
        assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/b_init_s0"));
        assert_mysql_s0(&mut conn_mysql, &format!("{proto_label}/mysql_init_s0"));

        // =====================================================================
        // Scenario 1 & 2:
        //   A opens explicit BEGIN, assigns XID, runs uncommitted UPDATE on
        //   id=1 (acquiring pessimistic row lock + MDL + XID lock), prepares
        //   3 statements (filling 100% of max_prepared_stmt_count=3), and
        //   pauses BOTH a materialized table portal (p_tbl) and a live
        //   streaming SRF portal (p_srf).
        //
        //   - Verify Close('P') and Close('S') ONLY free the target object,
        //     keep A connected in T, keep row & XID locks held (blocked waiter
        //     stays blocked!), do NOT stealth-commit or roll back, and free
        //     prepared quota immediately on Close('S').
        //   - Verify invalid Close('X', ...) returns 08P01 ERROR without
        //     terminating the connection, and missing Close returns '3'.
        //   - Verify Terminate ('X', empty) without Sync/ROLLBACK/Close closes
        //     with immediate EOF (no Z/3/E/C), rolls back the UPDATE, releases
        //     the row lock (unblocking the waiting UPDATE so it computes
        //     10+100=110 rather than 111+100) and XID lock, reclaims all
        //     context/socket/ID/worker/statement/portal/stream/cache counts,
        //     leaves pre-existing MySQL healthy, and lets new A2 start in I
        //     and reuse all 3 prepared-statement quota slots!
        // =====================================================================
        {
            let (mut conn_a, pid_a, secret_a) = connect_pg_with_key(pg_addr, version);
            query_ok(&mut conn_a, "BEGIN", b'T', &format!("{proto_label}/s1_begin"));
            let xid_msgs = query_ok(
                &mut conn_a,
                "SELECT pg_catalog.txid_current()",
                b'T',
                &format!("{proto_label}/s1_xid"),
            );
            let a_xid = path_rows(&xid_msgs)[0][0]
                .clone()
                .expect("assigned txid_current");
            assert_eq!(
                active_xid_lock(&mut conn_b, &format!("{proto_label}/s1_b_sees_xid")),
                Some(a_xid.clone()),
                "{proto_label}: B must observe A's active XID lock"
            );

            let upd_msgs = query_ok(
                &mut conn_a,
                &format!("UPDATE public.{TABLE} SET v = 111 WHERE id = 1"),
                b'T',
                &format!("{proto_label}/s1_uncommitted_update"),
            );
            assert_eq!(upd_msgs[0], (b'C', b"UPDATE 1\0".to_vec()));
            assert_pg_rows_exact(
                &mut conn_b,
                &s0,
                b'I',
                &format!("{proto_label}/s1_b_s0_before_close"),
            );
            assert_mysql_s0(&mut conn_mysql, &format!("{proto_label}/s1_mysql_s0_before"));

            // Fill 100% of global prepared statement quota (3/3) on A.
            parse(&mut conn_a, "s_tbl", &select_sql, &[]);
            parse(&mut conn_a, "s_srf", srf_sql, &[]);
            parse(&mut conn_a, "s_upd", &update_param_sql, &[23, 23]);
            send(&mut conn_a, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_a),
                vec![
                    (b'1', vec![]),
                    (b'1', vec![]),
                    (b'1', vec![]),
                    (b'Z', b"T".to_vec()),
                ],
                "{proto_label}/s1_parse_3_statements"
            );

            // Confirm global prepared statement quota (3/3) is genuinely exhausted.
            parse(
                &mut conn_b,
                "b_over_quota",
                &format!("SELECT id FROM public.{TABLE} WHERE id = $1"),
                &[23],
            );
            send(&mut conn_b, b'S', b"");
            let over_resp = read_until_ready(&mut conn_b);
            assert_eq!(
                over_resp.len(),
                2,
                "{proto_label}/s1_quota_full: expected ErrorResponse + Z, got {over_resp:?}"
            );
            assert_eq!(over_resp[0].0, b'E');
            assert_eq!(over_resp[1], (b'Z', b"I".to_vec()));

            // Bind & pause BOTH a materialized table portal (p_tbl) and a live
            // streaming SRF portal (p_srf) on A with max_rows=1 + Flush.
            bind_empty(&mut conn_a, "p_tbl", "s_tbl");
            execute_limit(&mut conn_a, "p_tbl", 1);
            bind_empty(&mut conn_a, "p_srf", "s_srf");
            execute_limit(&mut conn_a, "p_srf", 1);
            send(&mut conn_a, b'H', b"");

            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            let (tbl_row_tag, tbl_row_body) = read(&mut conn_a);
            assert_eq!(tbl_row_tag, b'D');
            assert_eq!(
                decode_data_row_text(&tbl_row_body),
                vec![
                    Some("1".to_owned()),
                    Some("111".to_owned()),
                    Some("alpha".to_owned()),
                ],
                "{proto_label}/s1_p_tbl_sees_uncommitted_v111"
            );
            assert_eq!(
                read(&mut conn_a),
                (b's', vec![]),
                "{proto_label}/s1_p_tbl_suspended"
            );

            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            let (srf_row_tag, srf_row_body) = read(&mut conn_a);
            assert_eq!(srf_row_tag, b'D');
            assert_eq!(
                decode_data_row_text(&srf_row_body),
                vec![Some("1".to_owned())],
                "{proto_label}/s1_p_srf_first_row"
            );
            assert_eq!(
                read(&mut conn_a),
                (b's', vec![]),
                "{proto_label}/s1_p_srf_suspended"
            );

            let snap_before_close = pg_service.lifecycle_resource_snapshot();
            assert_eq!(snap_before_close.active, 2);
            assert_eq!(snap_before_close.sockets, 2);
            assert_eq!(snap_before_close.open_contexts, 2);
            assert_eq!(snap_before_close.allocated_connection_ids, 2);
            assert_eq!(snap_before_close.objects.active_statements, 3);
            assert_eq!(snap_before_close.objects.active_portals, 2);
            assert_eq!(snap_before_close.objects.active_streaming_portals, 1);
            assert!(snap_before_close.objects.active_statement_bytes > 0);
            assert!(snap_before_close.objects.active_portal_cached_bytes > 0);
            assert_eq!(observed_ids.allocated_count(), 3); // MySQL + B + A

            // Spawn real concurrent lock waiter on id=1 BEFORE testing Close vs Terminate.
            let (mut conn_waiter, pid_waiter, _) = connect_pg_with_key(pg_addr, version);
            let waiter_sql = format!("UPDATE public.{TABLE} SET v = v + 100 WHERE id = 1");
            let waiter_handle = thread::spawn(move || {
                let msgs = query(&mut conn_waiter, &waiter_sql);
                (conn_waiter, msgs)
            });

            // Deterministically wait until waiter is blocked in the real row lock table.
            let lock_wait_deadline = Instant::now() + CONVERGENCE_TIMEOUT;
            while probe_session.RuntimeLockWaitCount() == 0 {
                assert!(
                    Instant::now() < lock_wait_deadline,
                    "{proto_label}: waiter did not enter real row-lock wait on id=1"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                pg_service.executing_for_test(pid_waiter),
                "{proto_label}: waiter must be executing while blocked on A's row lock"
            );

            // 1a. Close('P', "p_tbl"): releases ONLY portal p_tbl; connection A stays
            //     alive in T, statement s_tbl survives, p_srf stays streaming, row lock
            //     and XID lock remain held (waiter stays blocked!), B still sees S0!
            close_obj(&mut conn_a, b'P', "p_tbl");
            send(&mut conn_a, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_a),
                vec![(b'3', vec![]), (b'Z', b"T".to_vec())],
                "{proto_label}/s1a_close_portal_keeps_tx_T"
            );
            let snap_after_close_p = pg_service.lifecycle_resource_snapshot();
            assert_eq!(snap_after_close_p.objects.active_statements, 3);
            assert_eq!(snap_after_close_p.objects.active_portals, 1);
            assert_eq!(snap_after_close_p.objects.active_streaming_portals, 1);
            assert!(
                snap_after_close_p.objects.active_portal_cached_bytes
                    < snap_before_close.objects.active_portal_cached_bytes,
                "{proto_label}/s1a_portal_cache_bytes_must_drop"
            );
            assert!(
                probe_session.RuntimeLockWaitCount() >= 1,
                "{proto_label}/s1a: Close('P') must NOT release A's row lock"
            );
            assert_eq!(
                active_xid_lock(&mut conn_b, &format!("{proto_label}/s1a_xid_still_held")),
                Some(a_xid.clone())
            );
            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s1a_b_s0"));

            // Re-bind "p_tbl" from surviving statement "s_tbl" and pause again at row 1.
            bind_empty(&mut conn_a, "p_tbl", "s_tbl");
            execute_limit(&mut conn_a, "p_tbl", 1);
            send(&mut conn_a, b'H', b"");
            assert_eq!(read(&mut conn_a), (b'2', vec![]));
            let (rebound_tag, rebound_body) = read(&mut conn_a);
            assert_eq!(rebound_tag, b'D');
            assert_eq!(
                decode_data_row_text(&rebound_body),
                vec![
                    Some("1".to_owned()),
                    Some("111".to_owned()),
                    Some("alpha".to_owned()),
                ]
            );
            assert_eq!(read(&mut conn_a), (b's', vec![]));
            assert_eq!(pg_service.object_accounting_snapshot().active_portals, 2);

            // 1b. Close('S', "s_upd"): frees 1 prepared statement handle and quota slot
            //     without closing A or ending T or releasing locks!
            close_obj(&mut conn_a, b'S', "s_upd");
            send(&mut conn_a, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_a),
                vec![(b'3', vec![]), (b'Z', b"T".to_vec())],
                "{proto_label}/s1b_close_stmt_keeps_tx_T"
            );
            let snap_after_close_s = pg_service.lifecycle_resource_snapshot();
            assert_eq!(snap_after_close_s.objects.active_statements, 2);
            assert_eq!(snap_after_close_s.objects.active_portals, 2);
            assert_eq!(snap_after_close_s.objects.active_streaming_portals, 1);
            assert!(
                snap_after_close_s.objects.active_statement_bytes
                    < snap_before_close.objects.active_statement_bytes
            );
            assert!(
                probe_session.RuntimeLockWaitCount() >= 1,
                "{proto_label}/s1b: Close('S') must NOT release A's row lock"
            );

            // Released prepared quota slot is immediately reusable by B!
            parse(
                &mut conn_b,
                "b_reuse_slot",
                &format!("SELECT id FROM public.{TABLE} WHERE id = $1"),
                &[23],
            );
            send(&mut conn_b, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_b),
                vec![(b'1', vec![]), (b'Z', b"I".to_vec())],
                "{proto_label}/s1b_b_reuses_closed_quota_slot"
            );
            close_obj(&mut conn_b, b'S', "b_reuse_slot");
            send(&mut conn_b, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_b),
                vec![(b'3', vec![]), (b'Z', b"I".to_vec())]
            );

            // Re-prepare s_upd on A so A once again fills 3/3 quota right before Terminate.
            parse(&mut conn_a, "s_upd", &update_param_sql, &[23, 23]);
            // 1c. Closing absent portal/statement returns CloseComplete ('3') with no error.
            close_obj(&mut conn_a, b'P', "no_such_portal");
            close_obj(&mut conn_a, b'S', "no_such_stmt");
            send(&mut conn_a, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_a),
                vec![
                    (b'1', vec![]),
                    (b'3', vec![]),
                    (b'3', vec![]),
                    (b'Z', b"T".to_vec()),
                ],
                "{proto_label}/s1c_reprepare_and_absent_close"
            );

            // 1d. Invalid Close target ('X' inside Close message, NOT Terminate!)
            //     must return ERROR 08P01 and keep connection B open and healthy.
            close_obj(&mut conn_b, b'X', "not_a_terminate");
            send(&mut conn_b, b'S', b"");
            let bad_close = read_until_ready(&mut conn_b);
            assert_eq!(bad_close.len(), 2);
            assert_eq!(bad_close[0].0, b'E');
            assert_eq!(error_severity(&bad_close[0].1), Some("ERROR"));
            assert_eq!(error_state(&bad_close[0].1), Some("08P01"));
            assert_eq!(bad_close[1], (b'Z', b"I".to_vec()));
            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s1d_b_alive"));

            // Peak accounting right before Terminate: 3 PG connections (B, A, waiter),
            // 3 prepared statements, 2 paused portals (1 cached + 1 streaming).
            let snap_before_term = pg_service.lifecycle_resource_snapshot();
            assert_eq!(snap_before_term.active, 3);
            assert_eq!(snap_before_term.sockets, 3);
            assert_eq!(snap_before_term.open_contexts, 3);
            assert_eq!(snap_before_term.allocated_connection_ids, 3);
            assert_eq!(snap_before_term.objects.active_statements, 3);
            assert_eq!(snap_before_term.objects.active_portals, 2);
            assert_eq!(snap_before_term.objects.active_streaming_portals, 1);
            assert!(snap_before_term.objects.active_portal_cached_bytes > 0);
            assert!(snap_before_term.objects.active_statement_bytes > 0);
            assert_eq!(observed_ids.allocated_count(), 4); // MySQL + B + A + waiter

            // 2. Send Terminate ('X', empty) on A with NO Sync, NO ROLLBACK, NO Close!
            terminate_and_expect_eof(conn_a, &format!("{proto_label}/s2_terminate_a"));

            // Waiting UPDATE on id=1 must unblock immediately after A's rollback & lock release,
            // and apply +100 onto S0's rolled-back v=10 (producing 110, NOT 211)!
            let (conn_waiter, waiter_msgs) = waiter_handle.join().unwrap();
            assert!(
                !waiter_msgs.iter().any(|m| m.0 == b'E'),
                "{proto_label}/s2_waiter_update_failed: {waiter_msgs:?}"
            );
            assert_eq!(waiter_msgs[0], (b'C', b"UPDATE 1\0".to_vec()));
            assert_eq!(waiter_msgs.last(), Some(&(b'Z', b"I".to_vec())));
            assert_eq!(probe_session.RuntimeLockWaitCount(), 0);

            // B observes exact 110 (proving A rolled back to 10 AND released row lock) and
            // no active XID lock remains in pg_locks!
            assert_pg_rows_exact(
                &mut conn_b,
                &s0_rows_with_v1(110),
                b'I',
                &format!("{proto_label}/s2_b_confirms_rollback_and_lock_release"),
            );
            assert_eq!(
                active_xid_lock(&mut conn_b, &format!("{proto_label}/s2_xid_lock_released")),
                None,
                "{proto_label}: A's XID lock must be released on Terminate"
            );

            // Restore id=1 back to S0 (v=10) and close waiter cleanly.
            query_ok(
                &mut conn_b,
                &format!("UPDATE public.{TABLE} SET v = 10 WHERE id = 1"),
                b'I',
                &format!("{proto_label}/s2_restore_s0"),
            );
            terminate_and_expect_eof(conn_waiter, &format!("{proto_label}/s2_terminate_waiter"));
            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s2_b_s0"));

            // Existing MySQL connection continues real reads unaffected!
            assert_mysql_s0(&mut conn_mysql, &format!("{proto_label}/s2_mysql_reads_s0"));

            // Verify all PG context/socket/ID/worker and object counters converged to B-only!
            let snap_after_term = wait_pg_converged(
                &pg_service,
                &observed_ids,
                1,
                2,
                &format!("{proto_label}/s2_post_terminate_convergence"),
            );
            assert!(snap_after_term.peak_open_contexts >= 3);
            assert!(snap_after_term.peak_allocated_connection_ids >= 3);
            assert!(snap_after_term.objects.peak_statements >= 3);
            assert!(snap_after_term.objects.peak_portals >= 2);
            assert!(snap_after_term.objects.peak_statement_bytes > 0);
            assert!(snap_after_term.objects.peak_portal_cached_bytes > 0);
            assert_eq!(
                pg_service.active_connection_id_for_test(pid_a),
                None,
                "{proto_label}: terminated A pid must be unregistered"
            );

            // New PG connection A2 starts clean in I with fresh cancel secret, sees S0,
            // sees no leaked objects from A, and can allocate ALL 3 released quota slots!
            let (mut conn_a2, _pid_a2, secret_a2) = connect_pg_with_key(pg_addr, version);
            assert_ne!(
                secret_a2, secret_a,
                "{proto_label}: A2 must receive a fresh cancel secret"
            );
            assert_pg_rows_exact(&mut conn_a2, &s0, b'I', &format!("{proto_label}/s2_a2_s0"));

            describe_obj(&mut conn_a2, b'S', "s_tbl");
            send(&mut conn_a2, b'S', b"");
            let missing_s = read_until_ready(&mut conn_a2);
            assert_eq!(missing_s[0].0, b'E');
            assert_eq!(error_state(&missing_s[0].1), Some("26000"));
            assert_eq!(missing_s.last(), Some(&(b'Z', b"I".to_vec())));

            describe_obj(&mut conn_a2, b'P', "p_tbl");
            send(&mut conn_a2, b'S', b"");
            let missing_p = read_until_ready(&mut conn_a2);
            assert_eq!(missing_p[0].0, b'E');
            assert_eq!(error_state(&missing_p[0].1), Some("34000"));
            assert_eq!(missing_p.last(), Some(&(b'Z', b"I".to_vec())));

            // Quota reuse proof: A2 allocates all 3 slots of max_prepared_stmt_count=3!
            parse(&mut conn_a2, "a2_s1", &select_sql, &[]);
            parse(&mut conn_a2, "a2_s2", srf_sql, &[]);
            parse(&mut conn_a2, "a2_s3", &update_param_sql, &[23, 23]);
            send(&mut conn_a2, b'S', b"");
            assert_eq!(
                read_until_ready(&mut conn_a2),
                vec![
                    (b'1', vec![]),
                    (b'1', vec![]),
                    (b'1', vec![]),
                    (b'Z', b"I".to_vec()),
                ],
                "{proto_label}/s2_a2_reuses_all_3_prepared_slots"
            );
            assert_eq!(pg_service.object_accounting_snapshot().active_statements, 3);
            terminate_and_expect_eof(conn_a2, &format!("{proto_label}/s2_terminate_a2"));
            wait_pg_converged(
                &pg_service,
                &observed_ids,
                1,
                2,
                &format!("{proto_label}/s2_after_a2_terminate"),
            );
        }

        // =====================================================================
        // Scenario 3: Extended implicit DML transaction (NO BEGIN, NO Sync)
        //   with paused portal -> Terminate rolls back instead of committing.
        // =====================================================================
        {
            let (mut conn_imp, _, _) = connect_pg_with_key(pg_addr, version);
            parse(
                &mut conn_imp,
                "s_imp_u",
                &format!("UPDATE public.{TABLE} SET v = 222 WHERE id = 1"),
                &[],
            );
            bind_empty(&mut conn_imp, "p_imp_u", "s_imp_u");
            execute_limit(&mut conn_imp, "p_imp_u", 0);
            parse(&mut conn_imp, "s_imp_r", &select_sql, &[]);
            bind_empty(&mut conn_imp, "p_imp_r", "s_imp_r");
            execute_limit(&mut conn_imp, "p_imp_r", 1);
            send(&mut conn_imp, b'H', b"");

            assert_eq!(read(&mut conn_imp), (b'1', vec![]));
            assert_eq!(read(&mut conn_imp), (b'2', vec![]));
            assert_eq!(read(&mut conn_imp), (b'C', b"UPDATE 1\0".to_vec()));
            assert_eq!(read(&mut conn_imp), (b'1', vec![]));
            assert_eq!(read(&mut conn_imp), (b'2', vec![]));
            let (r_tag, r_body) = read(&mut conn_imp);
            assert_eq!(r_tag, b'D');
            assert_eq!(
                decode_data_row_text(&r_body),
                vec![
                    Some("1".to_owned()),
                    Some("222".to_owned()),
                    Some("alpha".to_owned()),
                ]
            );
            assert_eq!(read(&mut conn_imp), (b's', vec![]));

            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s3_b_before"));
            let imp_obj = pg_service.object_accounting_snapshot();
            assert_eq!(imp_obj.active_statements, 2);
            assert_eq!(imp_obj.active_portals, 2);
            assert!(imp_obj.active_portal_cached_bytes > 0);

            terminate_and_expect_eof(conn_imp, &format!("{proto_label}/s3_terminate_implicit"));
            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s3_b_after"));
            assert_mysql_s0(&mut conn_mysql, &format!("{proto_label}/s3_mysql_after"));
            wait_pg_converged(
                &pg_service,
                &observed_ids,
                1,
                2,
                &format!("{proto_label}/s3_converged"),
            );
        }

        // =====================================================================
        // Scenario 4: Failed/aborted extended state (E + extended.failed=true,
        //   waiting for Sync) with prepared statements and paused portal ->
        //   Terminate closes immediately with EOF (no Sync, no Z) and rolls back.
        // =====================================================================
        {
            let (mut conn_fail, _, _) = connect_pg_with_key(pg_addr, version);
            query_ok(&mut conn_fail, "BEGIN", b'T', &format!("{proto_label}/s4_begin"));
            query_ok(
                &mut conn_fail,
                &format!("UPDATE public.{TABLE} SET v = 333 WHERE id = 1"),
                b'T',
                &format!("{proto_label}/s4_upd"),
            );
            parse(&mut conn_fail, "s_fail_r", &select_sql, &[]);
            bind_empty(&mut conn_fail, "p_fail_r", "s_fail_r");
            execute_limit(&mut conn_fail, "p_fail_r", 1);
            parse(
                &mut conn_fail,
                "s_fail_dup",
                &format!("INSERT INTO public.{TABLE} VALUES (1, 999, 'dup')"),
                &[],
            );
            bind_empty(&mut conn_fail, "p_fail_dup", "s_fail_dup");
            execute_limit(&mut conn_fail, "p_fail_dup", 0);
            send(&mut conn_fail, b'H', b"");

            assert_eq!(read(&mut conn_fail), (b'1', vec![]));
            assert_eq!(read(&mut conn_fail), (b'2', vec![]));
            assert_eq!(read(&mut conn_fail).0, b'D');
            assert_eq!(read(&mut conn_fail), (b's', vec![]));
            assert_eq!(read(&mut conn_fail), (b'1', vec![]));
            assert_eq!(read(&mut conn_fail), (b'2', vec![]));
            let (err_tag, err_body) = read(&mut conn_fail);
            assert_eq!(err_tag, b'E');
            assert_eq!(error_state(&err_body), Some("23505"));

            // Now extended.failed == true and tx is aborted (E); Terminate WITHOUT Sync!
            terminate_and_expect_eof(conn_fail, &format!("{proto_label}/s4_terminate_in_failed"));
            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s4_b_after"));
            assert_mysql_s0(&mut conn_mysql, &format!("{proto_label}/s4_mysql_after"));
            wait_pg_converged(
                &pg_service,
                &observed_ids,
                1,
                2,
                &format!("{proto_label}/s4_converged"),
            );
        }

        // =====================================================================
        // Scenario 5: Malformed Terminate ('X' with non-empty body) while
        //   holding uncommitted UPDATE + prepared statement + paused portal ->
        //   rejects with FATAL 08P01, closes socket, rolls back, releases locks
        //   and all tracked resources.
        // =====================================================================
        {
            let (mut conn_bad_x, _, _) = connect_pg_with_key(pg_addr, version);
            query_ok(&mut conn_bad_x, "BEGIN", b'T', &format!("{proto_label}/s5_begin"));
            query_ok(
                &mut conn_bad_x,
                &format!("UPDATE public.{TABLE} SET v = 444 WHERE id = 1"),
                b'T',
                &format!("{proto_label}/s5_upd"),
            );
            parse(&mut conn_bad_x, "s_bx", &select_sql, &[]);
            bind_empty(&mut conn_bad_x, "p_bx", "s_bx");
            execute_limit(&mut conn_bad_x, "p_bx", 1);
            send(&mut conn_bad_x, b'H', b"");
            assert_eq!(read(&mut conn_bad_x), (b'1', vec![]));
            assert_eq!(read(&mut conn_bad_x), (b'2', vec![]));
            assert_eq!(read(&mut conn_bad_x).0, b'D');
            assert_eq!(read(&mut conn_bad_x), (b's', vec![]));

            // Send invalid non-empty Terminate frame (length 5, 1 extra byte).
            send(&mut conn_bad_x, b'X', b"x");
            let (fatal_tag, fatal_body) = read(&mut conn_bad_x);
            assert_eq!(fatal_tag, b'E', "{proto_label}/s5_expected_fatal_error");
            assert_eq!(error_severity(&fatal_body), Some("FATAL"));
            assert_eq!(error_state(&fatal_body), Some("08P01"));
            let mut eof = [0u8; 8];
            match conn_bad_x.read(&mut eof) {
                Ok(0) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::BrokenPipe
                    ) => {}
                other => panic!("{proto_label}/s5_expected_eof_after_fatal: {other:?}"),
            }
            drop(conn_bad_x);

            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{proto_label}/s5_b_after"));
            query_ok(
                &mut conn_b,
                &format!("UPDATE public.{TABLE} SET v = 10 WHERE id = 1"),
                b'I',
                &format!("{proto_label}/s5_b_write_confirms_lock_free"),
            );
            assert_mysql_s0(&mut conn_mysql, &format!("{proto_label}/s5_mysql_after"));
            wait_pg_converged(
                &pg_service,
                &observed_ids,
                1,
                2,
                &format!("{proto_label}/s5_converged"),
            );
        }

        // =====================================================================
        // Scenario 6: 3 repeated full Terminate cycles confirming deterministic
        //   quota reuse and zero resource drift across consecutive rounds.
        // =====================================================================
        for round in 0..3 {
            let round_label = format!("{proto_label}/s6_round_{round}");
            let (mut conn_r, _, _) = connect_pg_with_key(pg_addr, version);
            query_ok(&mut conn_r, "BEGIN", b'T', &format!("{round_label}/begin"));
            query_ok(
                &mut conn_r,
                &format!("UPDATE public.{TABLE} SET v = {} WHERE id = 1", 500 + round),
                b'T',
                &format!("{round_label}/upd"),
            );
            parse(&mut conn_r, "r_s1", &select_sql, &[]);
            parse(&mut conn_r, "r_s2", srf_sql, &[]);
            parse(&mut conn_r, "r_s3", &update_param_sql, &[23, 23]);
            bind_empty(&mut conn_r, "r_p1", "r_s1");
            execute_limit(&mut conn_r, "r_p1", 1);
            bind_empty(&mut conn_r, "r_p2", "r_s2");
            execute_limit(&mut conn_r, "r_p2", 1);
            send(&mut conn_r, b'H', b"");
            assert_eq!(read(&mut conn_r), (b'1', vec![]));
            assert_eq!(read(&mut conn_r), (b'1', vec![]));
            assert_eq!(read(&mut conn_r), (b'1', vec![]));
            assert_eq!(read(&mut conn_r), (b'2', vec![]));
            assert_eq!(read(&mut conn_r).0, b'D');
            assert_eq!(read(&mut conn_r), (b's', vec![]));
            assert_eq!(read(&mut conn_r), (b'2', vec![]));
            assert_eq!(read(&mut conn_r).0, b'D');
            assert_eq!(read(&mut conn_r), (b's', vec![]));

            let round_obj = pg_service.object_accounting_snapshot();
            assert_eq!(round_obj.active_statements, MAX_PREPARED_QUOTA);
            assert_eq!(round_obj.active_portals, 2);
            assert_eq!(round_obj.active_streaming_portals, 1);

            terminate_and_expect_eof(conn_r, &format!("{round_label}/terminate"));
            assert_pg_rows_exact(&mut conn_b, &s0, b'I', &format!("{round_label}/b_s0"));
            assert_mysql_s0(&mut conn_mysql, &format!("{round_label}/mysql_s0"));
            wait_pg_converged(
                &pg_service,
                &observed_ids,
                1,
                2,
                &format!("{round_label}/converged"),
            );
        }

        // Close observer B for this protocol version and verify full PG zero convergence.
        terminate_and_expect_eof(conn_b, &format!("{proto_label}/terminate_b"));
        wait_pg_converged(
            &pg_service,
            &observed_ids,
            0,
            1,
            &format!("{proto_label}/all_pg_closed"),
        );
    }

    // -------------------------------------------------------------------------
    // Cleanup fixture outside transaction & verify full dual-listener teardown.
    // -------------------------------------------------------------------------
    {
        let (mut cleanup, _, _) = connect_pg_with_key(pg_addr, PROTOCOL_VERSION);
        query_ok(
            &mut cleanup,
            &format!("DROP TABLE public.{TABLE}"),
            b'I',
            "cleanup_drop_table",
        );
        terminate_and_expect_eof(cleanup, "cleanup_terminate");
    }
    wait_pg_converged(&pg_service, &observed_ids, 0, 1, "post_cleanup_pg_zero");

    // Pre-existing MySQL connection is STILL alive after all PG rounds!
    assert_eq!(
        mysql_query(&mut conn_mysql, "SELECT 1"),
        vec![vec![Some(b"1".to_vec())]]
    );
    drop(conn_mysql);
    drop(probe_session);

    server.0.close();
    let final_snap = pg_service.lifecycle_resource_snapshot();
    assert_eq!(final_snap.active, 0);
    assert_eq!(final_snap.sockets, 0);
    assert_eq!(final_snap.workers, 0);
    assert_eq!(final_snap.open_contexts, 0);
    assert_eq!(final_snap.allocated_connection_ids, 0);
    assert_eq!(final_snap.objects.active_statements, 0);
    assert_eq!(final_snap.objects.active_retired_statements, 0);
    assert_eq!(final_snap.objects.active_portals, 0);
    assert_eq!(final_snap.objects.active_streaming_portals, 0);
    assert_eq!(final_snap.objects.active_statement_bytes, 0);
    assert_eq!(final_snap.objects.active_portal_cached_bytes, 0);
    assert_eq!(observed_ids.allocated_count(), 0);
    assert!(TcpStream::connect(pg_addr).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
}
