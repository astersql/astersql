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
    assert!((4..1 << 20).contains(&length));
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
fn row(values: &[Option<&str>]) -> Vec<u8> {
    let mut body = (values.len() as i16).to_be_bytes().to_vec();
    for value in values {
        match value {
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(text) => {
                body.extend_from_slice(&(text.len() as i32).to_be_bytes());
                body.extend_from_slice(text.as_bytes());
            }
        }
    }
    body
}
fn oids(description: &[u8]) -> Vec<u32> {
    let count = i16::from_be_bytes(description[..2].try_into().unwrap()) as usize;
    let mut offset = 2;
    (0..count)
        .map(|_| {
            offset += description[offset..].iter().position(|b| *b == 0).unwrap() + 1;
            let oid = u32::from_be_bytes(description[offset + 6..offset + 10].try_into().unwrap());
            offset += 18;
            oid
        })
        .collect()
}
#[test]
fn common_type_oids_and_values() {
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
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = [196610u32.to_be_bytes().as_slice(), b"user\0root\0\0"].concat();
    socket
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&body).unwrap();
    assert_eq!(read(&mut socket).0, b'R');
    while read(&mut socket).0 != b'Z' {}

    for (sql, expected_oids, values) in [
        (
            "SELECT 1, -2, TRUE, FALSE, 'hello', NULL",
            vec![23, 23, 16, 16, 25, 25],
            vec![
                Some("1"),
                Some("-2"),
                Some("t"),
                Some("f"),
                Some("hello"),
                None,
            ],
        ),
        (
            "SELECT CAST(12.34 AS DECIMAL(8,2))",
            vec![1700],
            vec![Some("12.34")],
        ),
        (
            "SELECT CAST('2026-09-30' AS DATE)",
            vec![1082],
            vec![Some("2026-09-30")],
        ),
        (
            "SELECT CAST('2026-09-30 12:34:56' AS DATETIME)",
            vec![1114],
            vec![Some("2026-09-30 12:34:56")],
        ),
        (
            "SELECT CAST('12:34:56' AS TIME)",
            vec![1083],
            vec![Some("12:34:56")],
        ),
    ] {
        let result = query(&mut socket, sql);
        assert_eq!(
            result.iter().map(|m| m.0).collect::<Vec<_>>(),
            b"TDCZ",
            "{sql}: {result:?}"
        );
        assert_eq!(oids(&result[0].1), expected_oids, "{sql}");
        assert_eq!(result[1].1, row(&values), "{sql}");
    }
    send(&mut socket, b'X', b"");
    service.close();
}

#[test]
fn native_metadata_bridge_preserves_boolean_and_mysql_columns() {
    use crate::conn::{CancellationToken, SessionDriver};
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let driver = ConcreteSessionDriver::new_for_test(domain, BootstrapAuthMode::InsecureRootOnly);
    let context = driver.open_ctx(75001, 0, 45, "", None).unwrap();
    let integer = context
        .execute_query("SELECT 1 AS v", false, &CancellationToken::new())
        .unwrap()
        .remove(0);
    let boolean = context
        .execute_query("SELECT TRUE AS v", false, &CancellationToken::new())
        .unwrap()
        .remove(0);
    assert_eq!(integer.columns, boolean.columns); // Existing MySQL fallback unchanged.
    assert_eq!(integer.rows, boolean.rows);
    let flag = astersql_parser_mysql::r#type::IsBooleanFlag;
    assert_eq!(integer.native_types[0].flags & flag, 0);
    assert_ne!(boolean.native_types[0].flags & flag, 0);
    context.close().unwrap();
}

#[test]
fn unsigned_binary_and_unsupported_types() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let column = ColumnInfo {
        schema: String::new(),
        table: String::new(),
        org_table: String::new(),
        name: "v".into(),
        org_name: String::new(),
        charset: 63,
        column_length: 0,
        column_type: 8,
        flags: 32,
        decimals: 0,
        default_value: None,
    };
    let mut result = QueryResult {
        columns: vec![column],
        rows: vec![vec![Value::Unsigned(u64::MAX)]],
        native_types: vec![NativeType {
            code: 8,
            flags: 32,
            length: 20,
            decimal: 0,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    let messages = crate::pg_result::encode(&result, "SELECT").unwrap();
    assert_eq!(oids(&messages[0].1), vec![1700]);
    assert_eq!(messages[1].1, row(&[Some("18446744073709551615")]));
    result.native_types[0].code = 252;
    result.columns[0].column_type = 252;
    result.rows = vec![vec![Value::Bytes(vec![0, 255, 92])]];
    let messages = crate::pg_result::encode(&result, "SELECT").unwrap();
    assert_eq!(oids(&messages[0].1), vec![17]);
    assert_eq!(messages[1].1, row(&[Some("\\x00ff5c")]));
    result.native_types[0].code = 245;
    result.columns[0].column_type = 245; // JSON is outside the first-stage type set.
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
    // NULL must not allow an unsupported native JSON type to masquerade as
    // a PG catalog text array before value encoding rejects its contents.
    result.rows = vec![vec![Value::Null]];
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
    result.native_types[0].code = 11;
    result.columns[0].column_type = 11;
    result.rows = vec![vec![Value::Text("25:00:00".into())]];
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
    result.native_types[0].code = 10;
    result.columns[0].column_type = 10;
    result.rows = vec![vec![Value::Text("0000-00-00".into())]];
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
    result.native_types = vec![
        NativeType {
            code: 10,
            flags: 0,
            length: 0,
            decimal: 0,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        };
        2
    ];
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
}

#[test]
fn missing_original_metadata_is_explicitly_unsupported() {
    use crate::conn::{ColumnInfo, QueryResult, Value};
    // A real query always supplies native metadata, so construct the invalid
    // protocol boundary directly instead of bootstrapping a full SQL session.
    let result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "1".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 1,
            column_type: 8,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        rows: vec![vec![Value::Signed(1)]],
        ..QueryResult::default()
    };
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
}

#[test]
fn catalog_char_and_acl_wire_types() {
    let metadata = crate::pg_catalog::CatalogQuery::parse(
        "SELECT 'x'::char AS kind, T.relacl FROM pg_class T",
    )
    .unwrap()
    .unwrap()
    .metadata();
    let result = crate::conn::QueryResult {
        columns: metadata.columns,
        native_types: metadata.native_types,
        rows: vec![vec![
            crate::conn::Value::Text("x".into()),
            crate::conn::Value::Null,
        ]],
        ..Default::default()
    };
    let messages = crate::pg_result::encode(&result, "SELECT").unwrap();
    assert_eq!(oids(&messages[0].1), vec![1042, 1034]);
    assert_eq!(messages[1].1, row(&[Some("x"), None]));
}

#[test]
fn pg_binary_native_results() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 0,
            column_type: 8,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: 8,
            flags: 0,
            length: 0,
            decimal: 0,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    for (code, flags, value, expected) in [
        (
            8,
            0,
            Value::Signed(i64::MIN),
            i64::MIN.to_be_bytes().to_vec(),
        ),
        (2, 0, Value::Signed(-2), (-2i16).to_be_bytes().to_vec()),
        (
            3,
            0,
            Value::Signed(i32::MAX as i64),
            i32::MAX.to_be_bytes().to_vec(),
        ),
        (
            1,
            astersql_parser_mysql::r#type::IsBooleanFlag,
            Value::Signed(0),
            vec![0],
        ),
        (4, 0, Value::Float(1.5), 1.5f32.to_be_bytes().to_vec()),
        (
            5,
            0,
            Value::Float(f64::INFINITY),
            f64::INFINITY.to_be_bytes().to_vec(),
        ),
        (
            10,
            0,
            Value::Text("1999-12-31".into()),
            (-1i32).to_be_bytes().to_vec(),
        ),
        (
            11,
            0,
            Value::Text("00:00:00.000001".into()),
            1i64.to_be_bytes().to_vec(),
        ),
        (
            12,
            0,
            Value::Text("1999-12-31 23:59:59.999999".into()),
            (-1i64).to_be_bytes().to_vec(),
        ),
        (
            crate::pg_result::CatalogColumnType::Int2Array as u8,
            0,
            Value::Text("{}".into()),
            [
                0i32.to_be_bytes().as_slice(),
                &0i32.to_be_bytes(),
                &21u32.to_be_bytes(),
            ]
            .concat(),
        ),
        (
            crate::pg_result::CatalogColumnType::Int2Vector as u8,
            0,
            Value::Text("1 -2".into()),
            [
                1i32.to_be_bytes().as_slice(),
                &0i32.to_be_bytes(),
                &21u32.to_be_bytes(),
                &2i32.to_be_bytes(),
                &0i32.to_be_bytes(),
                &2i32.to_be_bytes(),
                &1i16.to_be_bytes(),
                &2i32.to_be_bytes(),
                &(-2i16).to_be_bytes(),
            ]
            .concat(),
        ),
    ] {
        result.native_types[0].code = code;
        result.native_types[0].flags = flags;
        result.rows = vec![vec![value]];
        let messages = crate::pg_result::encode_formats(&result, "SELECT", &[1]).unwrap();
        assert_eq!(&messages[0].1[messages[0].1.len() - 2..], &[0, 1]);
        assert_eq!(
            messages[1].1,
            [
                1i16.to_be_bytes().as_slice(),
                &(expected.len() as i32).to_be_bytes(),
                &expected
            ]
            .concat()
        );
        result.rows = vec![vec![Value::Null]];
        assert_eq!(
            crate::pg_result::encode_formats(&result, "SELECT", &[1]).unwrap()[1].1,
            [1i16.to_be_bytes().as_slice(), &(-1i32).to_be_bytes()].concat()
        );
    }
    result.native_types[0].code = 252;
    result.columns[0].charset = 63;
    result.rows = vec![vec![Value::Bytes(vec![0, 255])]];
    assert_eq!(
        crate::pg_result::encode_formats(&result, "SELECT", &[1]).unwrap()[1].1,
        [
            1i16.to_be_bytes().as_slice(),
            &2i32.to_be_bytes(),
            &[0, 255]
        ]
        .concat()
    );
    assert!(crate::pg_result::encode_formats(&result, "SELECT", &[2]).is_err());
    assert!(crate::pg_result::encode_formats(&result, "SELECT", &[1, 0]).is_err());
    result.native_types[0].code = 2;
    result.columns[0].charset = 45;
    result.rows = vec![vec![Value::Signed(i64::MAX)]];
    assert!(crate::pg_result::encode_formats(&result, "SELECT", &[1]).is_err());
}

#[test]
fn pg_scalar_27_escape_output() {
    use crate::pg_result::bytea_escape;
    assert_eq!(bytea_escape(b""), b"");
    assert_eq!(bytea_escape(b" A~\\\x00\xff"), b" A~\\\\\\000\\377");
    for byte in 0..=255u8 {
        let encoded = bytea_escape(&[byte]);
        let expected = match byte {
            b'\\' => "\\\\".to_owned(),
            0x20..=0x7e => char::from(byte).to_string(),
            _ => format!("\\{byte:03o}"),
        };
        assert_eq!(encoded, expected.as_bytes(), "byte {byte}");
    }
}

#[test]
fn pg05_uuid_sql_wire_metadata_null_errors_and_recovery() {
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
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body = [196610u32.to_be_bytes().as_slice(), b"user\0root\0\0"].concat();
    socket
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&body).unwrap();
    while read(&mut socket).0 != b'Z' {}
    for (sql, expected) in [
        (
            "SELECT '{00112233445566778899AABBCCDDEEFF}'::text::uuid",
            Some("00112233-4455-6677-8899-aabbccddeeff"),
        ),
        ("SELECT NULL::uuid", None),
        ("SELECT NULL::uuid WHERE false", None),
    ] {
        let messages = query(&mut socket, sql);
        let description = &messages
            .iter()
            .find(|m| m.0 == b'T')
            .expect("RowDescription")
            .1;
        assert_eq!(oids(description), [2950]);
        let at = 2 + description[2..].iter().position(|b| *b == 0).unwrap() + 1;
        assert_eq!(&description[at + 10..at + 12], &16i16.to_be_bytes());
        assert_eq!(&description[at + 12..at + 16], &(-1i32).to_be_bytes());
        if sql.contains("WHERE") {
            assert!(!messages.iter().any(|m| m.0 == b'D'));
        } else {
            assert_eq!(
                messages.iter().find(|m| m.0 == b'D').unwrap().1,
                row(&[expected])
            );
        }
    }
    for (sql, state) in [
        ("SELECT 'bad'::uuid", "22P02"),
        ("SELECT NULL::int4::uuid WHERE false", "0A000"),
    ] {
        let messages = query(&mut socket, sql);
        let error = &messages
            .iter()
            .find(|m| m.0 == b'E')
            .expect("ErrorResponse")
            .1;
        assert!(
            error
                .windows(6)
                .any(|w| w == [b"C", state.as_bytes()].concat())
        );
        assert!(
            query(&mut socket, "SELECT NULL::uuid::text")
                .iter()
                .any(|m| m.0 == b'D')
        );
    }
    send(&mut socket, b'X', b"");
    service.close();
}

#[test]
fn pg05_uuid_output_codecs_metadata_and_null() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 36,
            column_type: 253,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: astersql_parser_mysql::r#type::TypePgUuid,
            flags: 0,
            length: -1,
            decimal: -1,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    // Every byte value includes arbitrary version/variant combinations.
    let mut samples = vec![
        [0; 16],
        [255; 16],
        [
            0, 17, 34, 51, 68, 85, 102, 119, 136, 153, 170, 187, 204, 221, 238, 255,
        ],
        [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128],
    ];
    samples.extend((0..=255).map(|byte| [byte; 16]));
    for bytes in samples {
        let text = astersql_types::pg_uuid::PgUuid::from_bytes(bytes).to_string();
        result.rows = vec![
            vec![Value::Null],
            vec![Value::Text(text.clone())],
            vec![Value::Null],
        ];
        for format in [0i16, 1] {
            let messages =
                crate::pg_result::encode_formats(&result, "SELECT", &[format as usize]).unwrap();
            let mut description = b"\0\x01v\0".to_vec();
            description.extend_from_slice(&[0; 6]);
            description.extend_from_slice(&2950u32.to_be_bytes());
            description.extend_from_slice(&16i16.to_be_bytes());
            description.extend_from_slice(&(-1i32).to_be_bytes());
            description.extend_from_slice(&format.to_be_bytes());
            assert_eq!(messages[0], (b'T', description.clone()));
            assert_eq!(messages[1], (b'D', row(&[None])));
            let payload = if format == 0 {
                text.as_bytes()
            } else {
                bytes.as_slice()
            };
            let expected = [
                1i16.to_be_bytes().as_slice(),
                &(payload.len() as i32).to_be_bytes(),
                payload,
            ]
            .concat();
            assert_eq!(messages[2], (b'D', expected));
            assert_eq!(messages[3], (b'D', row(&[None])));
            assert_eq!(messages[4], (b'C', b"SELECT 3\0".to_vec()));
            let saved = result.rows.clone();
            for rows in [vec![], vec![vec![Value::Null]; 2]] {
                result.rows = rows;
                let empty = crate::pg_result::encode_formats(&result, "SELECT", &[format as usize])
                    .unwrap();
                assert_eq!(empty[0], (b'T', description.clone()));
            }
            result.rows = saved;
        }
    }
    // The native type is required even when the visible MySQL column is text.
    result.native_types.clear();
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
}

#[test]
fn pg05_uuid_output_invalid_carrier_writes_no_messages() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 36,
            column_type: 253,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: astersql_parser_mysql::r#type::TypePgUuid,
            flags: 0,
            length: -1,
            decimal: -1,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let (mut server, _) = listener.accept().unwrap();
    for invalid in [
        Value::Text("bad".into()),
        Value::Bytes(vec![0; 16]),
        Value::Signed(0),
    ] {
        // A valid earlier row must not leak before a later invalid payload.
        result.rows = vec![
            vec![Value::Text("00112233-4455-6677-8899-aabbccddeeff".into())],
            vec![invalid],
        ];
        for format in [0, 1] {
            assert_eq!(
                crate::pg_result::encode_formats(&result, "SELECT", &[format as usize])
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
        }
        assert!(
            crate::pg_result::write_result(&mut server, &result, "SELECT", Default::default())
                .is_err()
        );
        let mut byte = [0];
        assert!(matches!(
            client.read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
    }
    result.rows = vec![vec![Value::Null]];
    result.native_types.clear();
    assert!(
        crate::pg_result::write_result(&mut server, &result, "SELECT", Default::default()).is_err()
    );
    assert!(client.read(&mut [0]).is_err());
}

#[test]
fn pg05_json_sql_wire_metadata_null_errors_and_recovery() {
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
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body = [196610u32.to_be_bytes().as_slice(), b"user\0root\0\0"].concat();
    socket
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&body).unwrap();
    while read(&mut socket).0 != b'Z' {}
    for (sql, expected) in [
        (
            r#"SELECT ' {"a":1.00,"a":1e9999} '::text::json"#,
            Some(r#" {"a":1.00,"a":1e9999} "#),
        ),
        ("SELECT NULL::json", None),
        ("SELECT NULL::json WHERE false", None),
    ] {
        let messages = query(&mut socket, sql);
        let description = &messages
            .iter()
            .find(|m| m.0 == b'T')
            .expect("RowDescription")
            .1;
        assert_eq!(oids(description), [114]);
        let at = 2 + description[2..].iter().position(|b| *b == 0).unwrap() + 1;
        assert_eq!(&description[at + 10..at + 12], &(-1i16).to_be_bytes());
        assert_eq!(&description[at + 12..at + 16], &(-1i32).to_be_bytes());
        if sql.contains("WHERE") {
            assert!(!messages.iter().any(|m| m.0 == b'D'));
        } else {
            assert_eq!(
                messages.iter().find(|m| m.0 == b'D').unwrap().1,
                row(&[expected])
            );
        }
    }
    for (sql, state) in [
        ("SELECT 'bad'::json", "22P02"),
        ("SELECT NULL::int4::json WHERE false", "0A000"),
    ] {
        let messages = query(&mut socket, sql);
        let error = &messages
            .iter()
            .find(|m| m.0 == b'E')
            .expect("ErrorResponse")
            .1;
        assert!(
            error
                .windows(6)
                .any(|w| w == [b"C", state.as_bytes()].concat())
        );
        assert!(
            query(&mut socket, "SELECT NULL::json::text")
                .iter()
                .any(|m| m.0 == b'D')
        );
    }
    send(&mut socket, b'X', b"");
    service.close();
}

#[test]
fn pg05_json_output_codecs_metadata_and_null() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 0,
            column_type: 253,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: astersql_parser_mysql::r#type::TypePgJson,
            flags: 0,
            length: -1,
            decimal: -1,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    for text in [
        "null",
        r#""null""#,
        "{}",
        "[]",
        "true",
        "false",
        "42",
        "-0",
        r#" { "b":1, "a":2,"b":3 } "#,
        "1e1000000",
        "9007199254740993",
        "18446744073709551616",
        "1.230e+02",
        "0.1234567890123456789012345678901234567890",
        "\t[true,false,null]\n",
        r#""中""#,
        r#""\u4e2d""#,
        r#""\u0000""#,
        r#""\uD800""#,
        r#"[null,{"x":[true,"中",1]}]"#,
    ] {
        let json = astersql_types::pg_json::PgJson::from_bytes(text.as_bytes()).unwrap();
        assert_eq!(json.as_bytes(), text.as_bytes());
        let text = text.to_owned();
        result.rows = vec![
            vec![Value::Null],
            vec![Value::Text(text.clone())],
            vec![Value::Null],
        ];
        for format in [0i16, 1] {
            let messages =
                crate::pg_result::encode_formats(&result, "SELECT", &[format as usize]).unwrap();
            let mut description = b"\0\x01v\0".to_vec();
            description.extend_from_slice(&[0; 6]);
            description.extend_from_slice(&114u32.to_be_bytes());
            description.extend_from_slice(&(-1i16).to_be_bytes());
            description.extend_from_slice(&(-1i32).to_be_bytes());
            description.extend_from_slice(&format.to_be_bytes());
            assert_eq!(messages[0], (b'T', description.clone()));
            assert_eq!(messages[1], (b'D', row(&[None])));
            let payload = text.as_bytes();
            let expected = [
                1i16.to_be_bytes().as_slice(),
                &(payload.len() as i32).to_be_bytes(),
                payload,
            ]
            .concat();
            assert_eq!(messages[2], (b'D', expected));
            assert_eq!(messages[3], (b'D', row(&[None])));
            assert_eq!(messages[4], (b'C', b"SELECT 3\0".to_vec()));
            let saved = result.rows.clone();
            for rows in [vec![], vec![vec![Value::Null]; 2]] {
                result.rows = rows;
                let empty = crate::pg_result::encode_formats(&result, "SELECT", &[format as usize])
                    .unwrap();
                assert_eq!(empty[0], (b'T', description.clone()));
            }
            result.rows = saved;
        }
    }
    // MySQL JSON cannot supply the PostgreSQL original-text identity, even
    // for NULL or empty sets. Ordinary text remains its own type.
    result.native_types[0].code = 245;
    for rows in [vec![], vec![vec![Value::Null]]] {
        result.rows = rows;
        for format in [0, 1] {
            assert!(crate::pg_result::encode_formats(&result, "SELECT", &[format]).is_err());
        }
    }
    result.native_types[0].code = 253;
    result.rows = vec![vec![Value::Text("null".into())]];
    assert_eq!(
        oids(&crate::pg_result::encode(&result, "SELECT").unwrap()[0].1),
        vec![25]
    );
    // The native type is required even when the visible MySQL column is text.
    result.native_types.clear();
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
}

#[test]
fn pg05_json_output_invalid_carrier_writes_no_messages() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 0,
            column_type: 253,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: astersql_parser_mysql::r#type::TypePgJson,
            flags: 0,
            length: -1,
            decimal: -1,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let (mut server, _) = listener.accept().unwrap();
    for invalid in [
        Value::Text("bad".into()),
        Value::Text(String::new()),
        Value::Text("{} []".into()),
        Value::Text("[1,]".into()),
        Value::Text("\x01{}".into()),
        Value::Text("\0".into()),
        Value::Bytes(b"null".to_vec()),
        Value::Signed(0),
        Value::Unsigned(0),
        Value::Float(1.0),
    ] {
        // A valid earlier row must not leak before a later invalid payload.
        result.rows = vec![vec![Value::Text("null".into())], vec![invalid]];
        for format in [0, 1] {
            assert_eq!(
                crate::pg_result::encode_formats(&result, "SELECT", &[format as usize])
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
        }
        assert!(
            crate::pg_result::write_result(&mut server, &result, "SELECT", Default::default())
                .is_err()
        );
        let mut byte = [0];
        assert!(matches!(
            client.read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
    }
    result.rows = vec![vec![Value::Null]];
    result.native_types.clear();
    assert!(
        crate::pg_result::write_result(&mut server, &result, "SELECT", Default::default()).is_err()
    );
    assert!(client.read(&mut [0]).is_err());
}

#[test]
fn pg05_jsonb_sql_wire_metadata_null_errors_and_recovery() {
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
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body = [196610u32.to_be_bytes().as_slice(), b"user\0root\0\0"].concat();
    socket
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&body).unwrap();
    while read(&mut socket).0 != b'Z' {}
    for (sql, expected) in [
        (
            r#"SELECT ' {"a":1.00,"a":3} '::text::jsonb"#,
            Some(r#"{"a": 3}"#),
        ),
        ("SELECT NULL::jsonb", None),
        ("SELECT NULL::jsonb WHERE false", None),
    ] {
        let messages = query(&mut socket, sql);
        let description = &messages
            .iter()
            .find(|m| m.0 == b'T')
            .expect("RowDescription")
            .1;
        assert_eq!(oids(description), [3802]);
        let at = 2 + description[2..].iter().position(|b| *b == 0).unwrap() + 1;
        assert_eq!(&description[at + 10..at + 12], &(-1i16).to_be_bytes());
        assert_eq!(&description[at + 12..at + 16], &(-1i32).to_be_bytes());
        if sql.contains("WHERE") {
            assert!(!messages.iter().any(|m| m.0 == b'D'));
        } else {
            assert_eq!(
                messages.iter().find(|m| m.0 == b'D').unwrap().1,
                row(&[expected])
            );
        }
    }
    for (sql, state) in [
        ("SELECT 'bad'::jsonb", "22P02"),
        ("SELECT NULL::int4::jsonb WHERE false", "0A000"),
    ] {
        let messages = query(&mut socket, sql);
        let error = &messages
            .iter()
            .find(|m| m.0 == b'E')
            .expect("ErrorResponse")
            .1;
        assert!(
            error
                .windows(6)
                .any(|w| w == [b"C", state.as_bytes()].concat())
        );
        assert!(
            query(&mut socket, "SELECT NULL::jsonb::text")
                .iter()
                .any(|m| m.0 == b'D')
        );
    }
    send(&mut socket, b'X', b"");
    service.close();
}

#[test]
fn pg05_jsonb_output_codecs_metadata_and_null() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 0,
            column_type: 253,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: astersql_parser_mysql::r#type::TypePgJsonb,
            flags: 0,
            length: -1,
            decimal: -1,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    for (input, canonical) in [
        ("null", "null"),
        (r#""null""#, r#""null""#),
        ("{}", "{}"),
        ("[]", "[]"),
        ("true", "true"),
        ("false", "false"),
        ("-0", "0"),
        (r#" { "aa":1, "b":2,"aa":3 } "#, r#"{"b": 2, "aa": 3}"#),
        (
            r#"{"a":1,"\u0061":2,"x":{"z":0,"z":3}}"#,
            r#"{"a": 2, "x": {"z": 3}}"#,
        ),
        ("18446744073709551617", "18446744073709551617"),
        ("1.230e-5", "0.00001230"),
        ("1.00", "1.00"),
        (
            "0.1234567890123456789012345678901234567890",
            "0.1234567890123456789012345678901234567890",
        ),
        (r#""\u4e2d\ud83d\ude00""#, r#""中😀""#),
        (
            r#"[null,{"x":[true,"中",1]},null]"#,
            r#"[null, {"x": [true, "中", 1]}, null]"#,
        ),
    ] {
        let json = astersql_types::pg_jsonb::PgJsonb::from_bytes(input.as_bytes()).unwrap();
        assert_eq!(json.as_str(), canonical);
        // Exercise both canonical execution carriers and accepted JSON spelling.
        let text = input.to_owned();
        result.rows = vec![
            vec![Value::Null],
            vec![Value::Text(text.clone())],
            vec![Value::Null],
        ];
        for format in [0i16, 1] {
            let messages =
                crate::pg_result::encode_formats(&result, "SELECT", &[format as usize]).unwrap();
            let mut description = b"\0\x01v\0".to_vec();
            description.extend_from_slice(&[0; 6]);
            description.extend_from_slice(&3802u32.to_be_bytes());
            description.extend_from_slice(&(-1i16).to_be_bytes());
            description.extend_from_slice(&(-1i32).to_be_bytes());
            description.extend_from_slice(&format.to_be_bytes());
            assert_eq!(messages[0], (b'T', description.clone()));
            assert_eq!(messages[1], (b'D', row(&[None])));
            let payload = if format == 1 {
                [b"\x01".as_slice(), canonical.as_bytes()].concat()
            } else {
                canonical.as_bytes().to_vec()
            };
            let payload = payload.as_slice();
            let expected = [
                1i16.to_be_bytes().as_slice(),
                &(payload.len() as i32).to_be_bytes(),
                payload,
            ]
            .concat();
            assert_eq!(messages[2], (b'D', expected));
            assert_eq!(messages[3], (b'D', row(&[None])));
            assert_eq!(messages[4], (b'C', b"SELECT 3\0".to_vec()));
            let saved = result.rows.clone();
            for rows in [vec![], vec![vec![Value::Null]; 2]] {
                result.rows = rows;
                let empty = crate::pg_result::encode_formats(&result, "SELECT", &[format as usize])
                    .unwrap();
                assert_eq!(empty[0], (b'T', description.clone()));
            }
            result.rows = saved;
        }
    }
    // MySQL JSON cannot supply the PostgreSQL JSONB identity, even
    // for NULL or empty sets. Ordinary text remains its own type.
    result.native_types[0].code = 245;
    for rows in [vec![], vec![vec![Value::Null]]] {
        result.rows = rows;
        for format in [0, 1] {
            assert!(crate::pg_result::encode_formats(&result, "SELECT", &[format]).is_err());
        }
    }
    result.native_types[0].code = 253;
    result.rows = vec![vec![Value::Text("null".into())]];
    assert_eq!(
        oids(&crate::pg_result::encode(&result, "SELECT").unwrap()[0].1),
        vec![25]
    );
    // The native type is required even when the visible MySQL column is text.
    result.native_types.clear();
    assert!(crate::pg_result::encode(&result, "SELECT").is_err());
}

#[test]
fn pg05_jsonb_output_invalid_carrier_writes_no_messages() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    let mut result = QueryResult {
        columns: vec![ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "v".into(),
            org_name: String::new(),
            charset: 45,
            column_length: 0,
            column_type: 253,
            flags: 0,
            decimals: 0,
            default_value: None,
        }],
        native_types: vec![NativeType {
            code: astersql_parser_mysql::r#type::TypePgJsonb,
            flags: 0,
            length: -1,
            decimal: -1,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        }],
        ..QueryResult::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let (mut server, _) = listener.accept().unwrap();
    for invalid in [
        Value::Text("bad".into()),
        Value::Text(String::new()),
        Value::Text("{} []".into()),
        Value::Text("[1,]".into()),
        Value::Text("\x01{}".into()),
        Value::Text("\0".into()),
        Value::Text(r#""\u0000""#.into()),
        Value::Text(r#""\uD800""#.into()),
        Value::Text("1e200000".into()),
        Value::Bytes(b"null".to_vec()),
        Value::Signed(0),
        Value::Unsigned(0),
        Value::Float(1.0),
    ] {
        // A valid earlier row must not leak before a later invalid payload.
        result.rows = vec![vec![Value::Text("null".into())], vec![invalid]];
        for format in [0, 1] {
            assert_eq!(
                crate::pg_result::encode_formats(&result, "SELECT", &[format as usize])
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
        }
        assert!(
            crate::pg_result::write_result(&mut server, &result, "SELECT", Default::default())
                .is_err()
        );
        let mut byte = [0];
        assert!(matches!(
            client.read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
    }
    result.rows = vec![vec![Value::Null]];
    result.native_types.clear();
    assert!(
        crate::pg_result::write_result(&mut server, &result, "SELECT", Default::default()).is_err()
    );
    assert!(client.read(&mut [0]).is_err());
}

// Independent wire fixtures: record_send samples from PostgreSQL 18.6; no
// production record/array encoder participates in constructing expectations.
#[test]
fn pg05_record_consumer_wire_four_directions() {
    struct ServiceGuard(Arc<PgService>);
    impl Drop for ServiceGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    fn until_ready(socket: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        let mut messages = vec![];
        loop {
            let m = read(socket);
            let done = m.0 == b'Z';
            messages.push(m);
            if done {
                return messages;
            }
        }
    }
    fn record(oid: u32, values: &[Option<&[u8]>]) -> Vec<u8> {
        let mut b = (values.len() as i32).to_be_bytes().to_vec();
        for v in values {
            b.extend(oid.to_be_bytes());
            if let Some(v) = v {
                b.extend((v.len() as i32).to_be_bytes());
                b.extend(*v);
            } else {
                b.extend((-1i32).to_be_bytes());
            }
        }
        b
    }
    fn record_quote(s: &str) -> String {
        if s.is_empty()
            || s.chars()
                .any(|c| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '"' | '\\'))
        {
            format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\"\""))
        } else {
            s.into()
        }
    }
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
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let service = ServiceGuard(service);
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body = [196610u32.to_be_bytes().as_slice(), b"user\0root\0\0"].concat();
    socket
        .write_all(&((body.len() + 4) as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&body).unwrap();
    until_ready(&mut socket);
    for (sql, text, binary) in [
        ("SELECT ROW(1)", "(1)", "00000001000000170000000400000001"),
        (
            "SELECT ROW((SELECT ROW(1,NULL)))",
            "(\"(1,)\")",
            "00000001000008c90000001800000002000000170000000400000001000002c1ffffffff",
        ),
        ("SELECT ROW(NULL)", "()", "00000001000002c1ffffffff"),
        (
            "SELECT ROW(1,ROW(2,NULL))",
            "(1,\"(2,)\")",
            "00000002000000170000000400000001000008c90000001800000002000000170000000400000002000002c1ffffffff",
        ),
        (
            "SELECT ROW('00000000000000000000000000000001'::uuid,' [1, 2] '::json,'{\"aa\":1,\"b\":2}'::jsonb,'{1,NULL}'::int4[],NULL::jsonb[])",
            "(00000000-0000-0000-0000-000000000001,\" [1, 2] \",\"{\"\"b\"\": 2, \"\"aa\"\": 1}\",\"{1,NULL}\",)",
            "0000000500000b8600000010000000000000000000000000000000010000007200000008205b312c20325d2000000eda00000012017b2262223a20322c20226161223a20317d000003ef0000002000000001000000010000001700000002000000010000000400000001ffffffff00000edfffffffff",
        ),
    ] {
        for format in [0i16, 1] {
            let parse = [b"\0".as_slice(), sql.as_bytes(), b"\0\0\0"].concat();
            send(&mut socket, b'P', &parse);
            let bind = [b"\0\0\0\0\0\0\0\x01".as_slice(), &format.to_be_bytes()].concat();
            send(&mut socket, b'B', &bind);
            send(&mut socket, b'D', b"P\0");
            send(&mut socket, b'E', b"\0\0\0\0\0");
            send(&mut socket, b'S', b"");
            let messages = until_ready(&mut socket);
            assert!(!messages.iter().any(|m| m.0 == b'E'), "{sql}: {messages:?}");
            assert_eq!(
                oids(&messages.iter().find(|m| m.0 == b'T').unwrap().1),
                [2249]
            );
            let expected = if format == 0 {
                text.as_bytes().to_vec()
            } else {
                hex(binary)
            };
            let data = [
                1i16.to_be_bytes().as_slice(),
                &(expected.len() as i32).to_be_bytes(),
                &expected,
            ]
            .concat();
            assert_eq!(
                messages.iter().find(|m| m.0 == b'D').unwrap().1,
                data,
                "{sql} format {format}"
            );
        }
    }
    for (oid, text, canonical, binary) in [
        (
            2950u32,
            "00000000000000000000000000000001",
            "00000000-0000-0000-0000-000000000001",
            hex("00000000000000000000000000000001"),
        ),
        (114, " [1, 2] ", " [1, 2] ", b" [1, 2] ".to_vec()),
        (
            3802,
            "{\"aa\":1,\"b\":2}",
            "{\"b\": 2, \"aa\": 1}",
            b"\x01{\"b\": 2, \"aa\": 1}".to_vec(),
        ),
        (
            1007,
            "[0:1]={1,NULL}",
            "[0:1]={1,NULL}",
            hex("00000001000000010000001700000002000000000000000400000001ffffffff"),
        ),
        (
            3807,
            "{\"null\",NULL}",
            "{\"null\",NULL}",
            hex("000000010000000100000eda000000020000000100000005016e756c6cffffffff"),
        ),
    ] {
        let mut parse = b"\0SELECT ROW($2,$1,$2)\0".to_vec();
        parse.extend(2i16.to_be_bytes());
        parse.extend(oid.to_be_bytes());
        parse.extend(oid.to_be_bytes());
        send(&mut socket, b'P', &parse);
        send(&mut socket, b'D', b"S\0");
        send(&mut socket, b'S', b"");
        let messages = until_ready(&mut socket);
        assert!(
            !messages.iter().any(|m| m.0 == b'E'),
            "oid {oid}: {messages:?}"
        );
        assert_eq!(
            messages.iter().find(|m| m.0 == b't').unwrap().1,
            [
                2i16.to_be_bytes().as_slice(),
                &oid.to_be_bytes(),
                &oid.to_be_bytes()
            ]
            .concat()
        );
        assert_eq!(
            oids(&messages.iter().find(|m| m.0 == b'T').unwrap().1),
            [2249]
        );
        for input in [0i16, 1] {
            for output in [0i16, 1] {
                for flip in [false, true] {
                    let payload = if input == 0 { text.as_bytes() } else { &binary };
                    let values = if flip {
                        [None, Some(payload)]
                    } else {
                        [Some(payload), None]
                    };
                    let mut bind = b"\0\0".to_vec();
                    bind.extend(1i16.to_be_bytes());
                    bind.extend(input.to_be_bytes());
                    bind.extend(2i16.to_be_bytes());
                    for v in values {
                        if let Some(v) = v {
                            bind.extend((v.len() as i32).to_be_bytes());
                            bind.extend(v);
                        } else {
                            bind.extend((-1i32).to_be_bytes());
                        }
                    }
                    bind.extend(1i16.to_be_bytes());
                    bind.extend(output.to_be_bytes());
                    send(&mut socket, b'B', &bind);
                    send(&mut socket, b'D', b"P\0");
                    send(&mut socket, b'E', b"\0\0\0\0\0");
                    send(&mut socket, b'S', b"");
                    let messages = until_ready(&mut socket);
                    assert!(
                        !messages.iter().any(|m| m.0 == b'E'),
                        "oid {oid} in {input} out {output}: {messages:?}"
                    );
                    let description = &messages.iter().find(|m| m.0 == b'T').unwrap().1;
                    assert_eq!(oids(description), [2249]);
                    assert_eq!(
                        &description[description.len() - 8..],
                        &[
                            (-1i16).to_be_bytes().as_slice(),
                            &(-1i32).to_be_bytes(),
                            &output.to_be_bytes()
                        ]
                        .concat()
                    );
                    let quoted = record_quote(canonical);
                    let expected = if output == 0 {
                        if flip {
                            format!("({quoted},,{quoted})")
                        } else {
                            format!("(,{quoted},)")
                        }
                        .into_bytes()
                    } else {
                        let v = Some(binary.as_slice());
                        if flip {
                            record(oid, &[v, None, v])
                        } else {
                            record(oid, &[None, v, None])
                        }
                    };
                    assert_eq!(
                        messages.iter().find(|m| m.0 == b'D').unwrap().1,
                        [
                            1i16.to_be_bytes().as_slice(),
                            &(expected.len() as i32).to_be_bytes(),
                            &expected
                        ]
                        .concat(),
                        "oid {oid} in {input} out {output} flip {flip}"
                    );
                }
            }
        }
    }
    for (sql, state) in [
        ("SELECT ROW(1)=ROW(1)", "0A000"),
        ("SELECT ARRAY[ROW(1)]", "0A000"),
        ("SELECT ROW(ARRAY[1,NULL])", "0A000"),
        ("SELECT ROW('bad'::uuid)", "22P02"),
    ] {
        let messages = query(&mut socket, sql);
        let error = &messages.iter().find(|m| m.0 == b'E').unwrap().1;
        assert!(
            error
                .windows(7)
                .any(|w| w == format!("C{state}\0").as_bytes()),
            "{messages:?}"
        );
        assert!(!messages.iter().any(|m| m.0 == b'D'));
        assert_eq!(query(&mut socket, "SELECT 1")[1].1, row(&[Some("1")]));
    }
    let mut parse = b"\0SELECT ROW($1)\0".to_vec();
    parse.extend(1i16.to_be_bytes());
    parse.extend(2249u32.to_be_bytes());
    send(&mut socket, b'P', &parse);
    send(&mut socket, b'E', b"\0\0\0\0\0");
    send(&mut socket, b'S', b"");
    let rejected = until_ready(&mut socket);
    assert!(
        rejected
            .iter()
            .find(|m| m.0 == b'E')
            .unwrap()
            .1
            .windows(7)
            .any(|w| w == b"C0A000\0")
    );
    assert!(!rejected.iter().any(|m| m.0 == b'D'));
    assert_eq!(query(&mut socket, "SELECT 1")[1].1, row(&[Some("1")]));
    send(&mut socket, b'X', b"");
    drop(socket);
    drop(service);
}

#[test]
fn pg_copy_14() {
    use crate::pg_copy::{
        CopyDirective, CopyEncoding, CopyTextDecoder, CopyTextEncoder, parse_copy_directive,
        validate_simple_copy_open,
    };
    use std::collections::BTreeMap;

    struct Copy14ServiceGuard(Option<Arc<PgService>>);
    impl Copy14ServiceGuard {
        fn close_and_check(&mut self) {
            if let Some(service) = self.0.take() {
                service.close();
                assert_eq!(
                    service.resource_counts(),
                    (0, 0, 0),
                    "cleanup/pg_service_resource_counts_zero"
                );
            }
        }
    }
    impl Drop for Copy14ServiceGuard {
        fn drop(&mut self) {
            if let Some(service) = self.0.take() {
                service.close();
            }
        }
    }

    fn error_state(body: &[u8]) -> Option<&str> {
        let mut cursor = body;
        while let Some((&code, rest)) = cursor.split_first() {
            if code == 0 {
                break;
            }
            let end = rest.iter().position(|&b| b == 0)?;
            if code == b'C' {
                return std::str::from_utf8(&rest[..end]).ok();
            }
            cursor = &rest[end + 1..];
        }
        None
    }

    fn multiset(items: Vec<Vec<u8>>) -> BTreeMap<Vec<u8>, usize> {
        let mut counts = BTreeMap::new();
        for item in items {
            *counts.entry(item).or_insert(0) += 1;
        }
        counts
    }

    fn exec_ok(sock: &mut TcpStream, sql: &str, expected_txn_status: u8) -> Vec<(u8, Vec<u8>)> {
        let messages = query(sock, sql);
        assert!(
            !messages.iter().any(|m| m.0 == b'E'),
            "exec_ok failed for `{sql}`: {messages:?}"
        );
        let last = messages.last().expect("expected ReadyForQuery Z");
        assert_eq!(last.0, b'Z', "exec_ok `{sql}`: expected trailing Z");
        assert_eq!(
            last.1,
            vec![expected_txn_status],
            "exec_ok `{sql}`: txn status mismatch"
        );
        messages
    }

    fn decode_data_rows(messages: &[(u8, Vec<u8>)]) -> Vec<Vec<Option<String>>> {
        let mut rows = Vec::new();
        for (tag, body) in messages {
            if *tag != b'D' {
                continue;
            }
            let col_count = i16::from_be_bytes(body[..2].try_into().unwrap()) as usize;
            let mut offset = 2usize;
            let mut cols = Vec::with_capacity(col_count);
            for _ in 0..col_count {
                let len = i32::from_be_bytes(body[offset..offset + 4].try_into().unwrap());
                offset += 4;
                if len < 0 {
                    cols.push(None);
                } else {
                    let len = len as usize;
                    let text = std::str::from_utf8(&body[offset..offset + len])
                        .unwrap()
                        .to_owned();
                    offset += len;
                    cols.push(Some(text));
                }
            }
            assert_eq!(offset, body.len(), "DataRow trailing bytes");
            rows.push(cols);
        }
        rows
    }

    fn select_rows(
        sock: &mut TcpStream,
        sql: &str,
        expected_txn_status: u8,
    ) -> Vec<Vec<Option<String>>> {
        let messages = exec_ok(sock, sql, expected_txn_status);
        decode_data_rows(&messages)
    }

    fn run_copy_out_ok(
        sock: &mut TcpStream,
        sql: &str,
        expected_cols: i16,
        expected_txn_status: u8,
        ctx: &str,
    ) -> (Vec<Vec<u8>>, u64) {
        send(sock, b'Q', &[sql.as_bytes(), b"\0"].concat());

        // 1. CopyOutResponse ('H'): L = 7 + 2N (overall=0, all column codes=0).
        let (h_tag, h_body) = read(sock);
        assert_eq!(
            h_tag,
            b'H',
            "{ctx}: expected CopyOutResponse H for `{sql}`, got `{}` ({h_body:?})",
            h_tag as char
        );
        let mut expected_h = vec![0u8];
        expected_h.extend_from_slice(&expected_cols.to_be_bytes());
        for _ in 0..expected_cols {
            expected_h.extend_from_slice(&0i16.to_be_bytes());
        }
        assert_eq!(
            h_body, expected_h,
            "{ctx}: CopyOutResponse H payload mismatch"
        );

        // 2. Zero or more CopyData ('d') frames until CopyDone ('c'). Never T/D or `\.` EOF line!
        let mut frames = Vec::new();
        loop {
            let (tag, body) = read(sock);
            assert!(
                tag != b'T' && tag != b'D',
                "{ctx}: COPY OUT must never emit T/D, got `{}`",
                tag as char
            );
            match tag {
                b'd' => {
                    assert!(
                        body.ends_with(b"\n"),
                        "{ctx}: text COPY OUT d frame must end with LF, got {body:?}"
                    );
                    assert_ne!(
                        body.as_slice(),
                        b"\\.\n",
                        "{ctx}: COPY OUT must never append script EOF terminator \\."
                    );
                    frames.push(body);
                }
                b'c' => {
                    assert!(
                        body.is_empty(),
                        "{ctx}: CopyDone c must have empty body (L=4), got {body:?}"
                    );
                    break;
                }
                other => {
                    panic!(
                        "{ctx}: unexpected tag `{}` ({other:#x}) during COPY OUT: {body:?}",
                        other as char
                    );
                }
            }
        }

        // 3. CommandComplete ('C'): "COPY <N>\0"
        let (c_tag, c_body) = read(sock);
        assert_eq!(
            c_tag,
            b'C',
            "{ctx}: expected CommandComplete C, got `{}` ({c_body:?})",
            c_tag as char
        );
        let expected_tag = format!("COPY {}\0", frames.len());
        assert_eq!(
            c_body,
            expected_tag.as_bytes(),
            "{ctx}: CommandComplete tag mismatch"
        );

        // 4. ReadyForQuery ('Z')
        let (z_tag, z_body) = read(sock);
        assert_eq!(z_tag, b'Z', "{ctx}: expected ReadyForQuery Z");
        assert_eq!(
            z_body,
            vec![expected_txn_status],
            "{ctx}: ReadyForQuery status mismatch"
        );

        let count = frames.len() as u64;
        (frames, count)
    }

    fn assert_copy_out_rejected_pre_h(
        sock: &mut TcpStream,
        sql: &str,
        expected_state: &str,
        expected_txn_status: u8,
        ctx: &str,
    ) {
        send(sock, b'Q', &[sql.as_bytes(), b"\0"].concat());
        let mut msgs = Vec::new();
        loop {
            let msg = read(sock);
            assert!(
                !matches!(msg.0, b'H' | b'G' | b'W' | b'd' | b'c' | b'T' | b'D'),
                "{ctx}: pre-H rejection for `{sql}` must never emit `{}`",
                msg.0 as char
            );
            let done = msg.0 == b'Z';
            msgs.push(msg);
            if done {
                break;
            }
        }
        assert_eq!(
            msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z'],
            "{ctx}: expected [E, Z] for `{sql}`, got {:?}",
            msgs.iter().map(|m| m.0 as char).collect::<Vec<_>>()
        );
        assert_eq!(
            error_state(&msgs[0].1),
            Some(expected_state),
            "{ctx}: SQLSTATE mismatch for `{sql}`, body={:?}",
            String::from_utf8_lossy(&msgs[0].1)
        );
        assert_eq!(
            msgs[1].1,
            vec![expected_txn_status],
            "{ctx}: ReadyForQuery status mismatch for `{sql}`"
        );
    }

    fn decode_copy_text_frames(
        frames: &[Vec<u8>],
        delimiter: u8,
        null_bytes: &[u8],
        col_count: usize,
    ) -> Vec<Vec<Option<String>>> {
        let cols: Vec<String> = (0..col_count).map(|i| format!("c{i}")).collect();
        let mut dec = CopyTextDecoder::new(delimiter, null_bytes.to_vec(), cols);
        let mut rows = Vec::new();
        for frame in frames {
            rows.extend(dec.feed(frame).unwrap());
        }
        if let Some(last) = dec.finish().unwrap() {
            rows.push(last);
        }
        assert!(
            !dec.eof_marker_seen(),
            "decoded COPY OUT stream must never trigger script EOF marker"
        );
        rows
    }

    // =========================================================================
    // 1. Unit tests for CopyTextEncoder options, escaping, encoding checks,
    //    parser modern/legacy forms, and pre-H option rejection boundaries.
    // =========================================================================
    {
        // 1a. CopyTextEncoder escaping, custom DELIMITER/NULL/ENCODING, and UTF-8 / NUL checks.
        let default_enc =
            CopyTextEncoder::new(b'\t', b"\\N".to_vec()).with_encoding(CopyEncoding::Utf8);
        assert_eq!(default_enc.delimiter(), b'\t');
        assert_eq!(default_enc.null_bytes(), b"\\N");
        assert_eq!(default_enc.encoding(), CopyEncoding::Utf8);
        assert_eq!(
            default_enc
                .encode_row_checked(&[
                    Some(b"\\.".to_vec()),
                    Some(b"\\N".to_vec()),
                    None,
                    Some(Vec::new()),
                    Some(b"a\x08b\x0cc\nd\re\tf\x0bg\\h".to_vec()),
                    Some("中文é🚀∅".as_bytes().to_vec()),
                ])
                .unwrap(),
            "\\\\.\t\\\\N\t\\N\t\ta\\bb\\fc\\nd\\re\\tf\\vg\\\\h\t中文é🚀∅\n".as_bytes(),
            "unit/1a/default_text_escapes"
        );
        // Single-column literal `\.` becomes `\\.\n` (never unescaped `\\.\n` EOF marker).
        assert_eq!(
            default_enc
                .encode_row_checked(&[Some(b"\\.".to_vec())])
                .unwrap(),
            b"\\\\.\n",
            "unit/1a/single_col_backslash_dot"
        );

        // Custom DELIMITER '|' still escapes TAB as \t, escapes | as \|, emits custom NULL.
        let pipe_enc = CopyTextEncoder::new(b'|', b"NA".to_vec());
        assert_eq!(
            pipe_enc
                .encode_row_checked(&[
                    None,
                    Some(b"NA".to_vec()),
                    Some(b"x|y\tz".to_vec()),
                    Some(b"\\N".to_vec()),
                    Some(b"\\.".to_vec()),
                ])
                .unwrap(),
            b"NA|NA|x\\|y\\tz|\\\\N|\\\\.\n",
            "unit/1a/pipe_delimiter_and_custom_null"
        );

        // Uppercase 'N' delimiter + custom NULL '<nil>' escapes both '\' and 'N' and round-trips!
        let n_enc = CopyTextEncoder::new(b'N', b"<nil>".to_vec());
        let n_encoded = n_enc
            .encode_row_checked(&[
                Some(b"BANANA".to_vec()),
                Some(b"\\N".to_vec()),
                None,
                Some(b"\\.".to_vec()),
            ])
            .unwrap();
        assert_eq!(
            n_encoded, b"BA\\NA\\NAN\\\\\\NN<nil>N\\\\.\n",
            "unit/1a/uppercase_N_delimiter_escaping"
        );
        let round_n = decode_copy_text_frames(&[n_encoded], b'N', b"<nil>", 4);
        assert_eq!(
            round_n,
            vec![vec![
                Some("BANANA".to_owned()),
                Some("\\N".to_owned()),
                None,
                Some("\\.".to_owned()),
            ]],
            "unit/1a/uppercase_N_delimiter_roundtrip"
        );

        // Control-char delimiter 0x1f + multibyte UTF-8 NULL '∅' round-trips byte-for-byte.
        let us_enc = CopyTextEncoder::new(0x1f, "∅".as_bytes().to_vec());
        let us_encoded = us_enc
            .encode_row_checked(&[None, Some(b"a\x1fb".to_vec()), Some(b"".to_vec())])
            .unwrap();
        let mut expected_us = "∅".as_bytes().to_vec();
        expected_us.push(0x1f);
        expected_us.extend_from_slice(b"a\\\x1fb");
        expected_us.push(0x1f);
        expected_us.push(b'\n');
        assert_eq!(
            us_encoded, expected_us,
            "unit/1a/control_delim_multibyte_null"
        );
        let round_us = decode_copy_text_frames(&[us_encoded], 0x1f, "∅".as_bytes(), 3);
        assert_eq!(
            round_us,
            vec![vec![None, Some("a\x1fb".to_owned()), Some(String::new())]],
            "unit/1a/control_delim_roundtrip"
        );

        // Checked encoder rejects embedded NUL and invalid UTF-8 bytes with 22021.
        let nul_err = default_enc
            .encode_row_checked(&[Some(b"ab\x00cd".to_vec())])
            .expect_err("unit/1a/nul_must_reject");
        assert_eq!(nul_err.state, "22021");
        let utf8_err = default_enc
            .encode_row_checked(&[Some(vec![0xff, 0xfe])])
            .expect_err("unit/1a/invalid_utf8_must_reject");
        assert_eq!(utf8_err.state, "22021");

        // 1b. Modern & legacy text COPY OUT option forms (table & query) open cleanly.
        for (label, sql, want_delim, want_null) in [
            (
                "modern_with",
                "COPY public.t TO STDOUT WITH (FORMAT text, DELIMITER '|', NULL 'NA', ENCODING 'UTF8', HEADER false)",
                b'|',
                "NA",
            ),
            (
                "modern_no_with",
                "COPY public.t TO STDOUT (DELIMITER ';', NULL '', ENCODING 'UTF-8')",
                b';',
                "",
            ),
            (
                "legacy_as",
                "COPY public.t TO STDOUT DELIMITER AS '|' NULL AS '∅' ENCODING 'UNICODE'",
                b'|',
                "∅",
            ),
            (
                "legacy_using_delimiters",
                "COPY public.t TO STDOUT USING DELIMITERS '^' WITH NULL AS '\\NIL' ENCODING 'utf8'",
                b'^',
                "\\NIL",
            ),
            (
                "query_escape_delim",
                "COPY (SELECT 1, NULL) TO STDOUT WITH (DELIMITER E'\\x1f', NULL '<nil>', ENCODING 'UTF8')",
                0x1f,
                "<nil>",
            ),
        ] {
            let dir = parse_copy_directive(sql)
                .unwrap_or_else(|e| panic!("unit/1b/{label}: parse failed: {e:?}"))
                .unwrap();
            let stmt = validate_simple_copy_open(&dir)
                .unwrap_or_else(|e| panic!("unit/1b/{label}: gate failed: {e:?}"));
            let enc_resolved = stmt.options.effective_encoding("UTF8").unwrap();
            let encoder = CopyTextEncoder::from_options(&stmt.options, enc_resolved);
            assert_eq!(encoder.delimiter(), want_delim, "unit/1b/{label}: delim");
            assert_eq!(
                encoder.null_bytes(),
                want_null.as_bytes(),
                "unit/1b/{label}: null"
            );
            assert_eq!(encoder.encoding(), CopyEncoding::Utf8);
            assert!(matches!(dir, CopyDirective::Copy(_)));
        }

        // 1c. Pre-H rejection of illegal input-only options, CSV-only options,
        //     and invalid text DELIMITER / NULL / ENCODING values.
        for (label, sql, expected_state) in [
            ("input_only_where_table", "COPY public.t TO STDOUT WHERE id > 0", "0A000"),
            ("input_only_where_query", "COPY (SELECT 1) TO STDOUT WHERE true", "0A000"),
            ("input_only_default", "COPY public.t TO STDOUT WITH (DEFAULT 'x')", "0A000"),
            ("input_only_header_match", "COPY public.t TO STDOUT WITH (FORMAT text, HEADER match)", "0A000"),
            ("input_only_force_not_null_cols", "COPY public.t TO STDOUT WITH (FORCE_NOT_NULL (v))", "0A000"),
            ("input_only_force_not_null_star", "COPY public.t TO STDOUT WITH (FORCE_NOT_NULL *)", "0A000"),
            ("input_only_force_null_cols", "COPY public.t TO STDOUT WITH (FORCE_NULL (v))", "0A000"),
            ("input_only_force_null_star", "COPY public.t TO STDOUT WITH (FORCE_NULL *)", "0A000"),
            ("input_only_on_error_stop", "COPY public.t TO STDOUT WITH (ON_ERROR stop)", "0A000"),
            ("input_only_on_error_ignore", "COPY public.t TO STDOUT WITH (ON_ERROR ignore)", "0A000"),
            ("input_only_reject_limit", "COPY public.t TO STDOUT WITH (REJECT_LIMIT 5)", "0A000"),
            ("input_only_log_verbosity_def", "COPY public.t TO STDOUT WITH (LOG_VERBOSITY default)", "0A000"),
            ("input_only_log_verbosity_verb", "COPY public.t TO STDOUT WITH (LOG_VERBOSITY verbose)", "0A000"),
            ("input_only_freeze_bare", "COPY public.t TO STDOUT WITH (FREEZE)", "0A000"),
            ("input_only_freeze_true", "COPY public.t TO STDOUT WITH (FREEZE true)", "0A000"),
            ("input_only_freeze_false", "COPY public.t TO STDOUT WITH (FREEZE false)", "0A000"),
            ("input_only_legacy_freeze", "COPY public.t TO STDOUT WITH FREEZE", "0A000"),
            ("input_only_legacy_fnn", "COPY public.t TO STDOUT WITH FORCE NOT NULL v", "0A000"),
            ("csv_only_quote", "COPY public.t TO STDOUT WITH (FORMAT text, QUOTE '\"')", "0A000"),
            ("csv_only_escape", "COPY public.t TO STDOUT WITH (FORMAT text, ESCAPE '\\')", "0A000"),
            ("csv_only_force_quote_star", "COPY public.t TO STDOUT WITH (FORMAT text, FORCE_QUOTE *)", "0A000"),
            ("csv_only_force_quote_cols", "COPY public.t TO STDOUT WITH (FORMAT text, FORCE_QUOTE (v))", "0A000"),
            ("csv_only_legacy_fq", "COPY public.t TO STDOUT WITH FORCE QUOTE v", "0A000"),
            ("unopened_text_header_true", "COPY public.t TO STDOUT WITH (FORMAT text, HEADER true)", "0A000"),
            ("delim_empty", "COPY public.t TO STDOUT WITH (DELIMITER '')", "0A000"),
            ("delim_two_bytes", "COPY public.t TO STDOUT WITH (DELIMITER '||')", "0A000"),
            ("delim_multibyte_utf8", "COPY public.t TO STDOUT WITH (DELIMITER '中')", "0A000"),
            ("delim_lf", "COPY public.t TO STDOUT WITH (DELIMITER E'\\n')", "0A000"),
            ("delim_cr", "COPY public.t TO STDOUT WITH (DELIMITER E'\\r')", "0A000"),
            ("delim_nul", "COPY public.t TO STDOUT WITH (DELIMITER E'\\x00')", "22021"),
            ("delim_backslash", "COPY public.t TO STDOUT WITH (DELIMITER '\\')", "22023"),
            ("delim_dot", "COPY public.t TO STDOUT WITH (DELIMITER '.')", "22023"),
            ("delim_lower_a", "COPY public.t TO STDOUT WITH (DELIMITER 'a')", "22023"),
            ("delim_lower_z", "COPY public.t TO STDOUT WITH (DELIMITER 'z')", "22023"),
            ("delim_digit_0", "COPY public.t TO STDOUT WITH (DELIMITER '0')", "22023"),
            ("delim_digit_9", "COPY public.t TO STDOUT WITH (DELIMITER '9')", "22023"),
            ("delim_in_default_null", "COPY public.t TO STDOUT WITH (DELIMITER 'N')", "22023"),
            ("delim_in_custom_null", "COPY public.t TO STDOUT WITH (DELIMITER '|', NULL 'a|b')", "22023"),
            ("default_tab_in_null", "COPY public.t TO STDOUT WITH (NULL E'a\\tb')", "22023"),
            ("null_contains_lf", "COPY public.t TO STDOUT WITH (NULL E'a\\nb')", "0A000"),
            ("null_contains_cr", "COPY public.t TO STDOUT WITH (NULL E'a\\rb')", "0A000"),
            ("null_contains_nul", "COPY public.t TO STDOUT WITH (NULL E'a\\x00b')", "22021"),
            ("encoding_latin1", "COPY public.t TO STDOUT WITH (ENCODING 'LATIN1')", "0A000"),
            ("encoding_sql_ascii", "COPY public.t TO STDOUT WITH (ENCODING 'SQL_ASCII')", "0A000"),
            ("encoding_gbk", "COPY public.t TO STDOUT WITH (ENCODING 'GBK')", "0A000"),
            ("encoding_win1252", "COPY public.t TO STDOUT WITH (ENCODING 'WIN1252')", "0A000"),
            ("encoding_invalid", "COPY public.t TO STDOUT WITH (ENCODING 'NO_SUCH_ENC')", "22023"),
            ("encoding_empty", "COPY public.t TO STDOUT WITH (ENCODING '')", "22023"),
            ("duplicate_delim", "COPY public.t TO STDOUT WITH (DELIMITER '|', DELIMITER ';')", "42601"),
            ("duplicate_null", "COPY public.t TO STDOUT WITH (NULL 'a', NULL 'b')", "42601"),
            ("duplicate_encoding", "COPY public.t TO STDOUT WITH (ENCODING 'UTF8', ENCODING 'UTF-8')", "42601"),
        ] {
            let err = match parse_copy_directive(sql) {
                Err(err) => err,
                Ok(Some(dir)) => validate_simple_copy_open(&dir)
                    .expect_err(&format!("unit/1c/{label}: must reject `{sql}`")),
                Ok(None) => panic!("unit/1c/{label}: expected COPY directive for `{sql}`"),
            };
            assert_eq!(
                err.state, expected_state,
                "unit/1c/{label}: SQLSTATE mismatch for `{sql}` (msg={})",
                err.message
            );
        }
    }

    // =========================================================================
    // 2. Live TCP server over real shared ConcreteSessionDriver & storage.
    // =========================================================================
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
        Arc::new(CanonicalConnectionDomain::new(domain)),
        false,
    )
    .unwrap();
    let mut service = Copy14ServiceGuard(Some(service));

    let connect_pg = |version: u32| -> TcpStream {
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        sock.set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let startup = [
            version.to_be_bytes().as_slice(),
            b"user\0root\0database\0test\0client_encoding\0UTF8\0TimeZone\0UTC\0DateStyle\0ISO, MDY\0\0",
        ]
        .concat();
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

    // Setup fixture tables outside transaction.
    {
        let mut setup = connect_pg(196610);
        for sql in [
            "CREATE TABLE public.wire_copy_out14_text (id integer PRIMARY KEY, v text, extra text)",
            "CREATE TABLE public.wire_copy_out14_text_mirror (id integer PRIMARY KEY, v text, extra text)",
            "CREATE TABLE public.wire_copy_out14_single (v text)",
            "CREATE TABLE public.wire_copy_out14_empty (id integer PRIMARY KEY, v text)",
            "CREATE TABLE public.wire_copy_out14_temporal ( \
                id integer PRIMARY KEY, \
                d date, \
                tm time, \
                ts timestamp, \
                tstz timestamp with time zone, \
                iv interval \
            )",
            "CREATE TABLE public.wire_copy_out14_typed ( \
                id integer PRIMARY KEY, \
                flag boolean, \
                n numeric(10, 2), \
                f4 real, \
                f8 double precision, \
                raw bytea, \
                tm time, \
                js json, \
                jb jsonb \
            )",
            "CREATE TABLE public.wire_copy_out14_typed_mirror ( \
                id integer PRIMARY KEY, \
                flag boolean, \
                n numeric(10, 2), \
                f4 real, \
                f8 double precision, \
                raw bytea, \
                tm time, \
                js json, \
                jb jsonb \
            )",
        ] {
            exec_ok(&mut setup, sql, b'I');
        }

        // Seed wire_copy_out14_text with NULL, empty, literal \N / \., custom delimiters,
        // all control escapes, space, uppercase 'N', and multi-byte UTF-8.
        let seed_text = "COPY public.wire_copy_out14_text (id, v, extra) FROM STDIN";
        send(&mut setup, b'Q', &[seed_text.as_bytes(), b"\0"].concat());
        assert_eq!(read(&mut setup).0, b'G');
        let text_rows = [
            b"1\tplain|pipe;semi space\tNA\n".as_slice(),
            b"2\t\\N\t\\N\n".as_slice(),
            b"3\t\t\\N\n".as_slice(),
            b"4\t\\\\N\t\\\\.\n".as_slice(),
            b"5\t\\\\NIL\tBANANA\n".as_slice(),
            b"6\ta\\bb\\fc\\nd\\re\\tf\\vg\\\\h\t\x1funit\x1f\n".as_slice(),
            "7\t中文é🚀\t∅\n".as_bytes(),
        ]
        .concat();
        send(&mut setup, b'd', &text_rows);
        send(&mut setup, b'c', b"");
        assert_eq!(read(&mut setup), (b'C', b"COPY 7\0".to_vec()));
        assert_eq!(read(&mut setup), (b'Z', b"I".to_vec()));

        // Seed wire_copy_out14_single (1-column table specifically stressing `\.` and `\N`!).
        let seed_single = "COPY public.wire_copy_out14_single (v) FROM STDIN";
        send(&mut setup, b'Q', &[seed_single.as_bytes(), b"\0"].concat());
        assert_eq!(read(&mut setup).0, b'G');
        let single_rows = [
            b"\\\\.\n".as_slice(),
            b"\\\\N\n".as_slice(),
            b"\\N\n".as_slice(),
            b"\n".as_slice(),
            b"\\\\\\\\.\n".as_slice(),
            b"\\\\\\\\N\n".as_slice(),
            "中文é🚀\n".as_bytes(),
        ]
        .concat();
        send(&mut setup, b'd', &single_rows);
        send(&mut setup, b'c', b"");
        assert_eq!(read(&mut setup), (b'C', b"COPY 7\0".to_vec()));
        assert_eq!(read(&mut setup), (b'Z', b"I".to_vec()));

        // Seed wire_copy_out14_temporal covering UTC, DST boundaries, non-hour offsets,
        // fractional microseconds, infinity/-infinity, and NULL.
        let seed_temp = "COPY public.wire_copy_out14_temporal FROM STDIN";
        send(&mut setup, b'Q', &[seed_temp.as_bytes(), b"\0"].concat());
        assert_eq!(read(&mut setup).0, b'G');
        let temp_rows = [
            b"1\t2026-04-15\t12:34:56\t2026-04-15 12:34:56\t2026-04-15 12:34:56.123456+00\t1 day 02:03:04\n".as_slice(),
            b"2\t2024-01-15\t00:00:00\t2024-01-15 12:00:00\t2024-01-15 12:00:00+00\t-00:30:00\n".as_slice(),
            b"3\t2024-11-03\t05:30:00\t2024-11-03 05:30:00\t2024-11-03 05:30:00+00\t00:00:00\n".as_slice(),
            b"4\t2024-11-03\t06:30:00\t2024-11-03 06:30:00\t2024-11-03 06:30:00+00\t1 year 2 mons 3 days 04:05:06\n".as_slice(),
            b"5\tinfinity\t23:59:59\t-infinity\tinfinity\t\\N\n".as_slice(),
            b"6\t-infinity\t\\N\tinfinity\t-infinity\t\\N\n".as_slice(),
            b"7\t\\N\t\\N\t\\N\t\\N\t\\N\n".as_slice(),
        ]
        .concat();
        send(&mut setup, b'd', &temp_rows);
        send(&mut setup, b'c', b"");
        assert_eq!(read(&mut setup), (b'C', b"COPY 7\0".to_vec()));
        assert_eq!(read(&mut setup), (b'Z', b"I".to_vec()));

        // Seed wire_copy_out14_typed (bytea, time, json, jsonb, float, numeric, bool).
        // Valid JSON `{"msg": "a:b\\N\\."}` has 2 backslashes in JSON text, so COPY IN
        // doubles each backslash to 4 backslashes on the wire (`\\\\\\\\` in a Rust byte literal).
        let seed_typed = "COPY public.wire_copy_out14_typed FROM STDIN";
        send(&mut setup, b'Q', &[seed_typed.as_bytes(), b"\0"].concat());
        assert_eq!(read(&mut setup).0, b'G');
        let typed_rows = [
            b"1\tt\t123.45\t1.5\t-2.25\t\\\\xdead00beef\t12:34:56\t{\"b\": 2, \"a\": 1}\t{\"b\": 2, \"a\": 1}\n".as_slice(),
            b"2\tf\t-0.50\t0.25\t3.125\t\\\\x\t00:00:00\t{\"msg\": \"a:b\\\\\\\\N\\\\\\\\.\"}\t{\"k\": \"v:1\"}\n".as_slice(),
            b"3\t\\N\t\\N\t-4.5\t6.75\t\\N\t\\N\t\\N\t\\N\n".as_slice(),
        ]
        .concat();
        send(&mut setup, b'd', &typed_rows);
        send(&mut setup, b'c', b"");
        assert_eq!(read(&mut setup), (b'C', b"COPY 3\0".to_vec()));
        assert_eq!(read(&mut setup), (b'Z', b"I".to_vec()));

        send(&mut setup, b'X', b"");
        let mut eof = [0u8; 1];
        assert_eq!(setup.read(&mut eof).unwrap(), 0);
    }

    let mut eof = [0u8; 1];

    // =========================================================================
    // 3. Run full live wire scenarios across BOTH PG protocol 3.0 and 3.2.
    // =========================================================================
    for (proto_label, version) in [("proto_3_0", 196608u32), ("proto_3_2", 196610u32)] {
        let mut conn_a = connect_pg(version);
        let mut conn_b = connect_pg(version);

        // 3a. Single-column `\.` and `\N` real data escaping — never emits script `\.` EOF line.
        {
            let expected_single: Vec<Vec<u8>> = vec![
                b"\\\\.\n".to_vec(),
                b"\\\\N\n".to_vec(),
                b"\\N\n".to_vec(),
                b"\n".to_vec(),
                b"\\\\\\\\.\n".to_vec(),
                b"\\\\\\\\N\n".to_vec(),
                "中文é🚀\n".as_bytes().to_vec(),
            ];
            for (tag, sql) in [
                ("table_single", "COPY public.wire_copy_out14_single TO STDOUT"),
                (
                    "query_single",
                    "COPY (SELECT v FROM public.wire_copy_out14_single) TO STDOUT",
                ),
            ] {
                let (frames, count) = run_copy_out_ok(
                    &mut conn_a,
                    sql,
                    1,
                    b'I',
                    &format!("{proto_label}/3a/{tag}"),
                );
                assert_eq!(count, 7, "{proto_label}/3a/{tag}: count");
                assert_eq!(
                    multiset(frames),
                    multiset(expected_single.clone()),
                    "{proto_label}/3a/{tag}: exact bytes"
                );
            }
        }

        // 3b. Custom DELIMITER / NULL / ENCODING byte-exact output (modern, no-WITH,
        //     legacy DELIMITER AS / NULL AS, USING DELIMITERS, empty NULL, control
        //     delimiter + multibyte NULL, space delimiter + backslash NULL, uppercase 'N'
        //     delimiter + round-trip, ':' delimiter on typed columns + round-trip, zero rows).
        {
            let expected_pipe_na: Vec<Vec<u8>> = vec![
                b"1|plain\\|pipe;semi space|NA\n".to_vec(),
                b"2|NA|NA\n".to_vec(),
                b"3||NA\n".to_vec(),
                b"4|\\\\N|\\\\.\n".to_vec(),
                b"5|\\\\NIL|BANANA\n".to_vec(),
                b"6|a\\bb\\fc\\nd\\re\\tf\\vg\\\\h|\x1funit\x1f\n".to_vec(),
                "7|中文é🚀|∅\n".as_bytes().to_vec(),
            ];
            for (tag, sql, ordered) in [
                (
                    "modern_with_table",
                    "COPY public.wire_copy_out14_text TO STDOUT WITH (FORMAT text, DELIMITER '|', NULL 'NA', ENCODING 'UTF8', HEADER false)",
                    false,
                ),
                (
                    "modern_no_with_query",
                    "COPY (SELECT id, v, extra FROM public.wire_copy_out14_text ORDER BY id) TO STDOUT (DELIMITER '|', NULL 'NA', ENCODING 'UTF-8')",
                    true,
                ),
                (
                    "legacy_as_table",
                    "COPY public.wire_copy_out14_text TO STDOUT DELIMITER AS '|' NULL AS 'NA' ENCODING 'UNICODE'",
                    false,
                ),
                (
                    "legacy_using_query",
                    "COPY (SELECT id, v, extra FROM public.wire_copy_out14_text ORDER BY id) TO STDOUT USING DELIMITERS '|' WITH NULL AS 'NA' ENCODING 'utf8'",
                    true,
                ),
            ] {
                let (frames, count) = run_copy_out_ok(
                    &mut conn_a,
                    sql,
                    3,
                    b'I',
                    &format!("{proto_label}/3b/{tag}"),
                );
                assert_eq!(count, 7, "{proto_label}/3b/{tag}: count");
                if ordered {
                    assert_eq!(
                        frames, expected_pipe_na,
                        "{proto_label}/3b/{tag}: ordered byte mismatch"
                    );
                } else {
                    assert_eq!(
                        multiset(frames),
                        multiset(expected_pipe_na.clone()),
                        "{proto_label}/3b/{tag}: multiset byte mismatch"
                    );
                }
            }

            // Empty NULL '' with ';' delimiter.
            let (semi_frames, semi_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY (SELECT id, v, extra FROM public.wire_copy_out14_text ORDER BY id) TO STDOUT WITH (DELIMITER ';', NULL '', ENCODING 'UNICODE')",
                3,
                b'I',
                &format!("{proto_label}/3b/semi_empty_null"),
            );
            assert_eq!(semi_cnt, 7);
            assert_eq!(
                semi_frames,
                vec![
                    b"1;plain|pipe\\;semi space;NA\n".to_vec(),
                    b"2;;\n".to_vec(),
                    b"3;;\n".to_vec(),
                    b"4;\\\\N;\\\\.\n".to_vec(),
                    b"5;\\\\NIL;BANANA\n".to_vec(),
                    b"6;a\\bb\\fc\\nd\\re\\tf\\vg\\\\h;\x1funit\x1f\n".to_vec(),
                    "7;中文é🚀;∅\n".as_bytes().to_vec(),
                ],
                "{proto_label}/3b/semi_empty_null: exact bytes"
            );

            // Control-char delimiter E'\x1f' + multibyte UTF-8 NULL '∅'.
            let (us_frames, us_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY (SELECT id, v, extra FROM public.wire_copy_out14_text WHERE id IN (2, 6, 7) ORDER BY id) TO STDOUT WITH (DELIMITER E'\\x1f', NULL '∅', ENCODING 'UTF8', HEADER false)",
                3,
                b'I',
                &format!("{proto_label}/3b/us_multibyte_null"),
            );
            assert_eq!(us_cnt, 3);
            assert_eq!(
                us_frames,
                vec![
                    "2\x1f∅\x1f∅\n".as_bytes().to_vec(),
                    b"6\x1fa\\bb\\fc\\nd\\re\\tf\\vg\\\\h\x1f\\\x1funit\\\x1f\n".to_vec(),
                    "7\x1f中文é🚀\x1f∅\n".as_bytes().to_vec(),
                ],
                "{proto_label}/3b/us_multibyte_null: exact bytes"
            );

            // Space delimiter ' ' + backslash custom NULL '\NIL': NULL emits '\NIL', data '\NIL' emits '\\NIL'.
            let (sp_frames, sp_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY (SELECT id, v, extra FROM public.wire_copy_out14_text WHERE id IN (1, 2, 5) ORDER BY id) TO STDOUT WITH (DELIMITER ' ', NULL '\\NIL')",
                3,
                b'I',
                &format!("{proto_label}/3b/space_backslash_null"),
            );
            assert_eq!(sp_cnt, 3);
            assert_eq!(
                sp_frames,
                vec![
                    b"1 plain|pipe;semi\\ space NA\n".to_vec(),
                    b"2 \\NIL \\NIL\n".to_vec(),
                    b"5 \\\\NIL BANANA\n".to_vec(),
                ],
                "{proto_label}/3b/space_backslash_null: exact bytes"
            );

            // Uppercase 'N' delimiter + '<nil>' NULL: escapes 'N' -> '\N', '\N' -> '\\\N',
            // and round-trips losslessly through COPY FROM STDIN into mirror table!
            let (n_frames, n_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER 'N', NULL '<nil>', ENCODING 'UTF8')",
                3,
                b'I',
                &format!("{proto_label}/3b/delim_N_table"),
            );
            assert_eq!(n_cnt, 7);
            assert_eq!(
                multiset(n_frames.clone()),
                multiset(vec![
                    b"1Nplain|pipe;semi spaceN\\NA\n".to_vec(),
                    b"2N<nil>N<nil>\n".to_vec(),
                    b"3NN<nil>\n".to_vec(),
                    b"4N\\\\\\NN\\\\.\n".to_vec(),
                    b"5N\\\\\\NILNBA\\NA\\NA\n".to_vec(),
                    b"6Na\\bb\\fc\\nd\\re\\tf\\vg\\\\hN\x1funit\x1f\n".to_vec(),
                    "7N中文é🚀N∅\n".as_bytes().to_vec(),
                ]),
                "{proto_label}/3b/delim_N_bytes"
            );
            exec_ok(&mut conn_a, "DELETE FROM public.wire_copy_out14_text_mirror", b'I');
            let copy_in_n =
                "COPY public.wire_copy_out14_text_mirror (id, v, extra) FROM STDIN WITH (DELIMITER 'N', NULL '<nil>', ENCODING 'UTF8')";
            send(&mut conn_a, b'Q', &[copy_in_n.as_bytes(), b"\0"].concat());
            assert_eq!(read(&mut conn_a).0, b'G');
            for frame in &n_frames {
                send(&mut conn_a, b'd', frame);
            }
            send(&mut conn_a, b'c', b"");
            assert_eq!(read(&mut conn_a), (b'C', b"COPY 7\0".to_vec()));
            assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
            assert_eq!(
                select_rows(
                    &mut conn_b,
                    "SELECT id, v, extra FROM public.wire_copy_out14_text_mirror ORDER BY id",
                    b'I',
                ),
                select_rows(
                    &mut conn_b,
                    "SELECT id, v, extra FROM public.wire_copy_out14_text ORDER BY id",
                    b'I',
                ),
                "{proto_label}/3b/delim_N_roundtrip_observer_b"
            );

            // Custom ':' delimiter on typed columns (escapes ':' inside time/json/jsonb and '\' in bytea)
            // plus lossless round-trip into typed mirror table!
            let (typed_frames, typed_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY (SELECT id, flag, n, f4, f8, raw, tm, js, jb FROM public.wire_copy_out14_typed ORDER BY id) TO STDOUT WITH (DELIMITER ':', NULL '<nil>')",
                9,
                b'I',
                &format!("{proto_label}/3b/colon_typed"),
            );
            assert_eq!(typed_cnt, 3);
            assert_eq!(
                typed_frames,
                vec![
                    b"1:t:123.45:1.5:-2.25:\\\\xdead00beef:12\\:34\\:56:{\"b\"\\: 2, \"a\"\\: 1}:{\"a\"\\: 1, \"b\"\\: 2}\n".to_vec(),
                    b"2:f:-0.50:0.25:3.125:\\\\x:00\\:00\\:00:{\"msg\"\\: \"a\\:b\\\\\\\\N\\\\\\\\.\"}:{\"k\"\\: \"v\\:1\"}\n".to_vec(),
                    b"3:<nil>:<nil>:-4.5:6.75:<nil>:<nil>:<nil>:<nil>\n".to_vec(),
                ],
                "{proto_label}/3b/colon_typed_bytes"
            );
            exec_ok(&mut conn_a, "DELETE FROM public.wire_copy_out14_typed_mirror", b'I');
            let copy_in_colon =
                "COPY public.wire_copy_out14_typed_mirror FROM STDIN WITH (DELIMITER ':', NULL '<nil>')";
            send(&mut conn_a, b'Q', &[copy_in_colon.as_bytes(), b"\0"].concat());
            assert_eq!(read(&mut conn_a).0, b'G');
            for frame in &typed_frames {
                send(&mut conn_a, b'd', frame);
            }
            send(&mut conn_a, b'c', b"");
            assert_eq!(read(&mut conn_a), (b'C', b"COPY 3\0".to_vec()));
            assert_eq!(read(&mut conn_a), (b'Z', b"I".to_vec()));
            assert_eq!(
                select_rows(
                    &mut conn_b,
                    "SELECT id, flag, n, f4, f8, raw, tm, js, jb FROM public.wire_copy_out14_typed_mirror ORDER BY id",
                    b'I',
                ),
                select_rows(
                    &mut conn_b,
                    "SELECT id, flag, n, f4, f8, raw, tm, js, jb FROM public.wire_copy_out14_typed ORDER BY id",
                    b'I',
                ),
                "{proto_label}/3b/colon_typed_roundtrip_observer_b"
            );

            // Zero rows with custom DELIMITER/NULL/ENCODING emits H, zero d frames, c, COPY 0, Z(I).
            let (empty_frames, empty_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY public.wire_copy_out14_empty TO STDOUT WITH (DELIMITER '|', NULL '∅', ENCODING 'UTF8')",
                2,
                b'I',
                &format!("{proto_label}/3b/zero_rows_custom_opts"),
            );
            assert_eq!(empty_cnt, 0);
            assert!(empty_frames.is_empty());
        }

        // 3c. Real TimeZone rendering on table COPY, query COPY, and timestamptz[] arrays
        //     across UTC, Asia/Shanghai, America/New_York (winter/DST/fall-back), Asia/Kathmandu,
        //     and concurrent isolation on connection B.
        {
            let b_utc_select = select_rows(
                &mut conn_b,
                "SELECT id, d, tm, ts, tstz, iv FROM public.wire_copy_out14_temporal ORDER BY id",
                b'I',
            );
            for (tz_label, tz_name, expected_tstz) in [
                (
                    "utc",
                    "UTC",
                    vec![
                        Some("2026-04-15 12:34:56.123456+00"),
                        Some("2024-01-15 12:00:00+00"),
                        Some("2024-11-03 05:30:00+00"),
                        Some("2024-11-03 06:30:00+00"),
                        Some("infinity"),
                        Some("-infinity"),
                        None,
                    ],
                ),
                (
                    "shanghai",
                    "Asia/Shanghai",
                    vec![
                        Some("2026-04-15 20:34:56.123456+08"),
                        Some("2024-01-15 20:00:00+08"),
                        Some("2024-11-03 13:30:00+08"),
                        Some("2024-11-03 14:30:00+08"),
                        Some("infinity"),
                        Some("-infinity"),
                        None,
                    ],
                ),
                (
                    "new_york_dst",
                    "America/New_York",
                    vec![
                        Some("2026-04-15 08:34:56.123456-04"),
                        Some("2024-01-15 07:00:00-05"),
                        Some("2024-11-03 01:30:00-04"),
                        Some("2024-11-03 01:30:00-05"),
                        Some("infinity"),
                        Some("-infinity"),
                        None,
                    ],
                ),
                (
                    "kathmandu_offset",
                    "Asia/Kathmandu",
                    vec![
                        Some("2026-04-15 18:19:56.123456+05:45"),
                        Some("2024-01-15 17:45:00+05:45"),
                        Some("2024-11-03 11:15:00+05:45"),
                        Some("2024-11-03 12:15:00+05:45"),
                        Some("infinity"),
                        Some("-infinity"),
                        None,
                    ],
                ),
            ] {
                exec_ok(&mut conn_a, &format!("SET TimeZone = '{tz_name}'"), b'I');

                let a_select = select_rows(
                    &mut conn_a,
                    "SELECT id, d, tm, ts, tstz, iv FROM public.wire_copy_out14_temporal ORDER BY id",
                    b'I',
                );
                let (tbl_frames, tbl_cnt) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY public.wire_copy_out14_temporal TO STDOUT",
                    6,
                    b'I',
                    &format!("{proto_label}/3c/{tz_label}/table"),
                );
                assert_eq!(tbl_cnt, 7);
                let mut tbl_decoded = decode_copy_text_frames(&tbl_frames, b'\t', b"\\N", 6);
                tbl_decoded.sort_by_key(|r| r[0].as_deref().unwrap().parse::<i32>().unwrap());
                assert_eq!(
                    tbl_decoded, a_select,
                    "{proto_label}/3c/{tz_label}: table COPY must match live SELECT"
                );

                let (qry_frames, qry_cnt) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY (SELECT id, d, tm, ts, tstz, iv FROM public.wire_copy_out14_temporal ORDER BY id) TO STDOUT",
                    6,
                    b'I',
                    &format!("{proto_label}/3c/{tz_label}/query"),
                );
                assert_eq!(qry_cnt, 7);
                let qry_decoded = decode_copy_text_frames(&qry_frames, b'\t', b"\\N", 6);
                assert_eq!(
                    qry_decoded, a_select,
                    "{proto_label}/3c/{tz_label}: query COPY must match live SELECT"
                );

                let got_tstz: Vec<Option<&str>> =
                    qry_decoded.iter().map(|r| r[4].as_deref()).collect();
                assert_eq!(
                    got_tstz, expected_tstz,
                    "{proto_label}/3c/{tz_label}: timestamptz values"
                );
                // Wall-clock date/time/timestamp columns MUST remain unshifted by TimeZone.
                assert_eq!(qry_decoded[0][1].as_deref(), Some("2026-04-15"));
                assert_eq!(qry_decoded[0][2].as_deref(), Some("12:34:56"));
                assert_eq!(qry_decoded[0][3].as_deref(), Some("2026-04-15 12:34:56"));

                // timestamptz[] array rendering in COPY query follows session TimeZone too.
                let arr_sql = "SELECT ARRAY['2026-04-15 12:34:56.123456+00'::timestamptz, NULL::timestamptz]";
                let arr_select = select_rows(&mut conn_a, arr_sql, b'I');
                let (arr_frames, arr_cnt) = run_copy_out_ok(
                    &mut conn_a,
                    &format!("COPY ({arr_sql}) TO STDOUT"),
                    1,
                    b'I',
                    &format!("{proto_label}/3c/{tz_label}/tstz_array"),
                );
                assert_eq!(arr_cnt, 1);
                assert_eq!(
                    decode_copy_text_frames(&arr_frames, b'\t', b"\\N", 1),
                    arr_select,
                    "{proto_label}/3c/{tz_label}: timestamptz[] COPY must match live SELECT"
                );

                // Connection B (still UTC) is completely isolated from connection A's TimeZone!
                let (b_frames, b_cnt) = run_copy_out_ok(
                    &mut conn_b,
                    "COPY (SELECT id, d, tm, ts, tstz, iv FROM public.wire_copy_out14_temporal ORDER BY id) TO STDOUT",
                    6,
                    b'I',
                    &format!("{proto_label}/3c/{tz_label}/conn_b_isolated"),
                );
                assert_eq!(b_cnt, 7);
                assert_eq!(
                    decode_copy_text_frames(&b_frames, b'\t', b"\\N", 6),
                    b_utc_select,
                    "{proto_label}/3c/{tz_label}: conn B must remain UTC"
                );
            }
            exec_ok(&mut conn_a, "RESET TimeZone", b'I');
        }

        // 3d. Real DateStyle & IntervalStyle rendering, SET LOCAL txn scoping, and isolation.
        {
            for (ds_label, ds_val, want_date, want_ts, want_tstz) in [
                ("mdy", "ISO, MDY", "2003-01-02", "2003-01-02 04:05:06", "2003-01-02 04:05:06+00"),
                ("dmy", "ISO, DMY", "2003-02-01", "2003-02-01 04:05:06", "2003-02-01 04:05:06+00"),
                ("ymd", "ISO, YMD", "2001-02-03", "2001-02-03 04:05:06", "2001-02-03 04:05:06+00"),
            ] {
                exec_ok(&mut conn_a, &format!("SET DateStyle = '{ds_val}'"), b'I');
                let q = "SELECT '01/02/03'::date, '01/02/03 04:05:06'::timestamp, '01/02/03 04:05:06+00'::timestamptz";
                let sel = select_rows(&mut conn_a, q, b'I');
                let (frames, cnt) = run_copy_out_ok(
                    &mut conn_a,
                    &format!("COPY ({q}) TO STDOUT"),
                    3,
                    b'I',
                    &format!("{proto_label}/3d/datestyle/{ds_label}"),
                );
                assert_eq!(cnt, 1);
                assert_eq!(
                    frames,
                    vec![format!("{want_date}\t{want_ts}\t{want_tstz}\n").into_bytes()],
                    "{proto_label}/3d/datestyle/{ds_label}: exact wire bytes"
                );
                assert_eq!(
                    decode_copy_text_frames(&frames, b'\t', b"\\N", 3),
                    sel,
                    "{proto_label}/3d/datestyle/{ds_label}: matches SELECT"
                );
                // Table date/timestamp output remains canonical ISO under every DateStyle order.
                let (tbl_date_frames, _) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY public.wire_copy_out14_temporal (id, d, ts) TO STDOUT",
                    3,
                    b'I',
                    &format!("{proto_label}/3d/datestyle/{ds_label}/table_iso"),
                );
                assert!(
                    tbl_date_frames.contains(&b"1\t2026-04-15\t2026-04-15 12:34:56\n".to_vec()),
                    "{proto_label}/3d/datestyle/{ds_label}: stored date/ts remains ISO"
                );
                // Independent connection B remains MDY!
                let (b_ds_frames, _) = run_copy_out_ok(
                    &mut conn_b,
                    &format!("COPY ({q}) TO STDOUT"),
                    3,
                    b'I',
                    &format!("{proto_label}/3d/datestyle/{ds_label}/conn_b_mdy"),
                );
                assert_eq!(
                    b_ds_frames,
                    vec![b"2003-01-02\t2003-01-02 04:05:06\t2003-01-02 04:05:06+00\n".to_vec()],
                    "{proto_label}/3d/datestyle/{ds_label}: conn B isolated"
                );
            }

            // Non-ISO DateStyle remains explicitly rejected (0A000) without mutating DateStyle.
            let bad_ds = query(&mut conn_a, "SET DateStyle = 'SQL, DMY'");
            assert_eq!(
                bad_ds.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{proto_label}/3d/bad_datestyle_messages"
            );
            assert_eq!(error_state(&bad_ds[0].1), Some("0A000"));
            assert_eq!(
                select_rows(&mut conn_a, "SELECT current_setting('DateStyle')", b'I'),
                vec![vec![Some("ISO, YMD".to_owned())]],
                "{proto_label}/3d/bad_datestyle_leaves_session_intact"
            );

            // IntervalStyle rendering on table COPY, query COPY, and interval[] arrays.
            for (iv_style, want_row1) in [
                ("postgres", "1 day 02:03:04"),
                ("iso_8601", "P1DT2H3M4S"),
                ("sql_standard", "1 2:03:04"),
                ("postgres_verbose", "@ 1 day 2 hours 3 mins 4 secs"),
            ] {
                exec_ok(&mut conn_a, &format!("SET IntervalStyle = '{iv_style}'"), b'I');
                let (tbl_iv, _) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY public.wire_copy_out14_temporal (id, iv) TO STDOUT",
                    2,
                    b'I',
                    &format!("{proto_label}/3d/interval/{iv_style}/table"),
                );
                assert!(
                    tbl_iv.contains(&format!("1\t{want_row1}\n").into_bytes()),
                    "{proto_label}/3d/interval/{iv_style}/table: got {tbl_iv:?}"
                );
                let (qry_iv, _) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY (SELECT id, iv FROM public.wire_copy_out14_temporal WHERE id = 1) TO STDOUT",
                    2,
                    b'I',
                    &format!("{proto_label}/3d/interval/{iv_style}/query"),
                );
                assert_eq!(qry_iv, vec![format!("1\t{want_row1}\n").into_bytes()]);
                let iv_arr_sql = "SELECT ARRAY['1 day 02:03:04'::interval, NULL::interval]";
                let iv_arr_sel = select_rows(&mut conn_a, iv_arr_sql, b'I');
                let (iv_arr_frames, _) = run_copy_out_ok(
                    &mut conn_a,
                    &format!("COPY ({iv_arr_sql}) TO STDOUT"),
                    1,
                    b'I',
                    &format!("{proto_label}/3d/interval/{iv_style}/array"),
                );
                assert_eq!(
                    decode_copy_text_frames(&iv_arr_frames, b'\t', b"\\N", 1),
                    iv_arr_sel,
                    "{proto_label}/3d/interval/{iv_style}/array: matches SELECT"
                );
            }
            exec_ok(&mut conn_a, "RESET IntervalStyle", b'I');
            exec_ok(&mut conn_a, "RESET DateStyle", b'I');
            exec_ok(&mut conn_a, "RESET TimeZone", b'I');

            // SET LOCAL DateStyle / TimeZone / IntervalStyle inside BEGIN -> applies in T,
            // reverts cleanly on both ROLLBACK and COMMIT!
            for end_cmd in ["ROLLBACK", "COMMIT"] {
                exec_ok(&mut conn_a, "BEGIN", b'T');
                exec_ok(&mut conn_a, "SET LOCAL DateStyle = 'ISO, DMY'", b'T');
                exec_ok(&mut conn_a, "SET LOCAL TimeZone = 'Asia/Tokyo'", b'T');
                exec_ok(&mut conn_a, "SET LOCAL IntervalStyle = 'iso_8601'", b'T');
                let (in_txn_frames, _) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY (SELECT '01/02/03'::date, '2026-04-15 12:34:56+00'::timestamptz, '1 day 02:03:04'::interval) TO STDOUT",
                    3,
                    b'T',
                    &format!("{proto_label}/3d/set_local/{end_cmd}/inside"),
                );
                assert_eq!(
                    in_txn_frames,
                    vec![b"2003-02-01\t2026-04-15 21:34:56+09\tP1DT2H3M4S\n".to_vec()],
                    "{proto_label}/3d/set_local/{end_cmd}/inside: local overrides active"
                );
                exec_ok(&mut conn_a, end_cmd, b'I');
                let (after_txn_frames, _) = run_copy_out_ok(
                    &mut conn_a,
                    "COPY (SELECT '01/02/03'::date, '2026-04-15 12:34:56+00'::timestamptz, '1 day 02:03:04'::interval) TO STDOUT",
                    3,
                    b'I',
                    &format!("{proto_label}/3d/set_local/{end_cmd}/after"),
                );
                assert_eq!(
                    after_txn_frames,
                    vec![b"2003-01-02\t2026-04-15 12:34:56+00\t1 day 02:03:04\n".to_vec()],
                    "{proto_label}/3d/set_local/{end_cmd}/after: reverted to session defaults"
                );
            }
        }

        // 3e. Real wire COPY (SELECT ...) TO STDOUT vs SELECT across opened PG types
        //     (uuid, int4range, numrange, arrays including bytea[]/text[], record, float specials).
        {
            let rich_sql = "SELECT \
                '00112233-4455-6677-8899-aabbccddeeff'::uuid, \
                '[1,10)'::int4range, \
                '[1.25,2.50]'::numrange, \
                ARRAY[1, NULL, 3]::int4[], \
                ARRAY['a\tb', 'c\nd', '\\\\N', '\\\\.', NULL]::text[], \
                ARRAY['abc', '', NULL]::bytea[], \
                ROW(1, 'x\ty', NULL)";
            let sel = select_rows(&mut conn_a, rich_sql, b'I');
            let (frames, cnt) = run_copy_out_ok(
                &mut conn_a,
                &format!("COPY ({rich_sql}) TO STDOUT WITH (DELIMITER '|', NULL '<nil>')"),
                7,
                b'I',
                &format!("{proto_label}/3e/rich_types_vs_select"),
            );
            assert_eq!(cnt, 1);
            assert_eq!(
                decode_copy_text_frames(&frames, b'|', b"<nil>", 7),
                sel,
                "{proto_label}/3e/rich_types_vs_select: decoded COPY matches SELECT"
            );

            // Special IEEE-754 float values (NaN, Infinity, -Infinity, -0) in text COPY OUT.
            let float_sql = "SELECT 'NaN'::real, 'Infinity'::double precision, '-Infinity'::double precision, '-0'::double precision";
            let float_sel = select_rows(&mut conn_a, float_sql, b'I');
            let (float_frames, float_cnt) = run_copy_out_ok(
                &mut conn_a,
                &format!("COPY ({float_sql}) TO STDOUT"),
                4,
                b'I',
                &format!("{proto_label}/3e/float_specials"),
            );
            assert_eq!(float_cnt, 1);
            assert_eq!(
                float_frames,
                vec![b"NaN\tInfinity\t-Infinity\t-0\n".to_vec()],
                "{proto_label}/3e/float_specials: exact bytes"
            );
            assert_eq!(
                decode_copy_text_frames(&float_frames, b'\t', b"\\N", 4),
                float_sel,
                "{proto_label}/3e/float_specials: matches SELECT"
            );
        }

        // 3f. Pre-H wire rejection of illegal input-only options, CSV-only options,
        //     invalid text DELIMITER/NULL/ENCODING, and aborted-transaction recovery.
        {
            for (name, sql, state) in [
                ("where_table", "COPY public.wire_copy_out14_text TO STDOUT WHERE id > 1", "0A000"),
                ("where_query", "COPY (SELECT id FROM public.wire_copy_out14_text) TO STDOUT WHERE id > 1", "0A000"),
                ("default_opt", "COPY public.wire_copy_out14_text TO STDOUT WITH (DEFAULT 'x')", "0A000"),
                ("header_match", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORMAT text, HEADER match)", "0A000"),
                ("force_not_null", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORCE_NOT_NULL (v))", "0A000"),
                ("force_null", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORCE_NULL *)", "0A000"),
                ("on_error_stop", "COPY public.wire_copy_out14_text TO STDOUT WITH (ON_ERROR stop)", "0A000"),
                ("on_error_ignore", "COPY public.wire_copy_out14_text TO STDOUT WITH (ON_ERROR ignore)", "0A000"),
                ("reject_limit", "COPY public.wire_copy_out14_text TO STDOUT WITH (REJECT_LIMIT 3)", "0A000"),
                ("log_verbosity", "COPY public.wire_copy_out14_text TO STDOUT WITH (LOG_VERBOSITY verbose)", "0A000"),
                ("freeze_true", "COPY public.wire_copy_out14_text TO STDOUT WITH (FREEZE true)", "0A000"),
                ("freeze_false", "COPY public.wire_copy_out14_text TO STDOUT WITH (FREEZE false)", "0A000"),
                ("legacy_freeze", "COPY public.wire_copy_out14_text TO STDOUT WITH FREEZE", "0A000"),
                ("legacy_fnn", "COPY public.wire_copy_out14_text TO STDOUT WITH FORCE NOT NULL v", "0A000"),
                ("csv_quote_in_text", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORMAT text, QUOTE '\"')", "0A000"),
                ("csv_escape_in_text", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORMAT text, ESCAPE '\\')", "0A000"),
                ("csv_force_quote_in_text", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORMAT text, FORCE_QUOTE *)", "0A000"),
                ("text_header_true", "COPY public.wire_copy_out14_text TO STDOUT WITH (FORMAT text, HEADER true)", "0A000"),
                ("delim_multibyte", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '||')", "0A000"),
                ("delim_utf8", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '中')", "0A000"),
                ("delim_lf", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER E'\\n')", "0A000"),
                ("delim_nul", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER E'\\x00')", "22021"),
                ("delim_backslash", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '\\')", "22023"),
                ("delim_dot", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '.')", "22023"),
                ("delim_lower_a", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER 'a')", "22023"),
                ("delim_digit_5", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '5')", "22023"),
                ("delim_N_default_null", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER 'N')", "22023"),
                ("delim_in_null", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '|', NULL 'a|b')", "22023"),
                ("null_lf", "COPY public.wire_copy_out14_text TO STDOUT WITH (NULL E'a\\nb')", "0A000"),
                ("null_nul", "COPY public.wire_copy_out14_text TO STDOUT WITH (NULL E'\\x00')", "22021"),
                ("encoding_latin1_table", "COPY public.wire_copy_out14_text TO STDOUT WITH (ENCODING 'LATIN1')", "0A000"),
                ("encoding_gbk_query", "COPY (SELECT 1) TO STDOUT WITH (ENCODING 'GBK')", "0A000"),
                ("encoding_invalid_table", "COPY public.wire_copy_out14_text TO STDOUT WITH (ENCODING 'NO_SUCH_ENC')", "22023"),
                ("encoding_invalid_query", "COPY (SELECT 1) TO STDOUT WITH (ENCODING 'NO_SUCH_ENC')", "22023"),
                ("dup_delim", "COPY public.wire_copy_out14_text TO STDOUT WITH (DELIMITER '|', DELIMITER ';')", "42601"),
            ] {
                assert_copy_out_rejected_pre_h(
                    &mut conn_a,
                    sql,
                    state,
                    b'I',
                    &format!("{proto_label}/3f/{name}"),
                );
            }

            // Inside BEGIN (T): illegal input-only option enters E pre-H; subsequent COPY
            // rejects with 25P02 pre-H; ROLLBACK restores I and healthy session state.
            exec_ok(&mut conn_a, "SET TimeZone = 'Asia/Shanghai'", b'I');
            exec_ok(&mut conn_a, "BEGIN", b'T');
            assert_copy_out_rejected_pre_h(
                &mut conn_a,
                "COPY public.wire_copy_out14_text TO STDOUT WITH (ON_ERROR ignore)",
                "0A000",
                b'E',
                &format!("{proto_label}/3f/txn_illegal_opt_enters_e"),
            );
            assert_copy_out_rejected_pre_h(
                &mut conn_a,
                "COPY public.wire_copy_out14_text TO STDOUT",
                "25P02",
                b'E',
                &format!("{proto_label}/3f/txn_aborted_25p02_pre_h"),
            );
            exec_ok(&mut conn_a, "ROLLBACK", b'I');
            let (recovered_frames, recovered_cnt) = run_copy_out_ok(
                &mut conn_a,
                "COPY (SELECT id, tstz FROM public.wire_copy_out14_temporal WHERE id = 1) TO STDOUT WITH (DELIMITER '|')",
                2,
                b'I',
                &format!("{proto_label}/3f/healthy_after_rollback"),
            );
            assert_eq!(recovered_cnt, 1);
            assert_eq!(
                recovered_frames,
                vec![b"1|2026-04-15 20:34:56.123456+08\n".to_vec()],
                "{proto_label}/3f/session_timezone_preserved_after_rollback"
            );
            exec_ok(&mut conn_a, "RESET TimeZone", b'I');
        }

        for sock in [&mut conn_a, &mut conn_b] {
            send(sock, b'X', b"");
            assert_eq!(sock.read(&mut eof).unwrap(), 0);
        }
    }

    // =========================================================================
    // 4. Cleanup fixtures outside transaction and verify resource counts (0,0,0).
    // =========================================================================
    {
        let mut cleanup = connect_pg(196610);
        for drop_sql in [
            "DROP TABLE public.wire_copy_out14_text",
            "DROP TABLE public.wire_copy_out14_text_mirror",
            "DROP TABLE public.wire_copy_out14_single",
            "DROP TABLE public.wire_copy_out14_empty",
            "DROP TABLE public.wire_copy_out14_temporal",
            "DROP TABLE public.wire_copy_out14_typed",
            "DROP TABLE public.wire_copy_out14_typed_mirror",
        ] {
            exec_ok(&mut cleanup, drop_sql, b'I');
        }
        send(&mut cleanup, b'X', b"");
        assert_eq!(cleanup.read(&mut eof).unwrap(), 0);
    }
    service.close_and_check();
    assert!(TcpStream::connect(addr).is_err());
}

#[test]
fn pg_lifecycle_25() {
    use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
    use crate::pg_client_integration_test::{mysql_handshake, mysql_query, start_client_server};
    use crate::pg_conn::{
        MAX_MESSAGE, PgOutputWriteFaultMode, install_output_write_fault,
        write_message_with_max_frame_bytes,
    };
    use crate::pg_protocol::{PROTOCOL_VERSION, PROTOCOL_VERSION_30};
    use crate::pg_result::{
        PG_FROZEN_OUTPUT_BUDGET_SPEC, PgOutputBoundKind, PgOutputBoundsBudget,
        PgResultMaterializationSnapshot, checked_output_bytea_text_field_length,
        checked_output_field_length, checked_output_frame_wire_length,
        checked_output_row_add_field, checked_output_row_base_bytes,
        checked_output_row_description_bytes, checked_output_row_total_bytes,
        encode_formats_interval_with_budget, encoding_sqlstate, output_bound_error_kind,
    };
    use std::io;
    use std::net::SocketAddr;
    use std::time::Instant;

    const IO_TIMEOUT: Duration = Duration::from_secs(15);
    const CONVERGENCE_TIMEOUT: Duration =
        Duration::from_millis(PG_FROZEN_OUTPUT_BUDGET_SPEC.resource_reclaim_deadline_ms);
    const TABLE: &str = "pg_lifecycle_25_probe";
    const SECRET_SENTINEL: &str = "PG25_SECRET_PAYLOAD_DO_NOT_LEAK";
    const MAX_TEST_WIRE_FRAME: usize = PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_frame_bytes + 4;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FieldDesc {
        name: String,
        table_oid: u32,
        attnum: i16,
        type_oid: u32,
        typlen: i16,
        typmod: i32,
        format: i16,
    }

    fn read_large(socket: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut header = [0u8; 5];
        socket.read_exact(&mut header).unwrap();
        let length = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        assert!(
            (4..=MAX_TEST_WIRE_FRAME).contains(&length),
            "pg_lifecycle_25: unexpected backend frame length {length} for tag `{}`",
            header[0] as char
        );
        let mut body = vec![0u8; length - 4];
        socket.read_exact(&mut body).unwrap();
        (header[0], body)
    }

    fn read_until_ready(socket: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        loop {
            let msg = read_large(socket);
            let done = msg.0 == b'Z';
            out.push(msg);
            if done {
                return out;
            }
        }
    }

    fn simple_query_large(socket: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
        send(socket, b'Q', &[sql.as_bytes(), b"\0"].concat());
        read_until_ready(socket)
    }

    fn parse_error_fields(body: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
        let mut severity = None;
        let mut code = None;
        let mut message = None;
        let mut at = 0usize;
        while at < body.len() && body[at] != 0 {
            let field = body[at];
            at += 1;
            let end = body[at..]
                .iter()
                .position(|b| *b == 0)
                .map(|p| at + p)
                .unwrap_or(body.len());
            let val = String::from_utf8_lossy(&body[at..end]).into_owned();
            match field {
                b'S' => severity = Some(val),
                b'C' => code = Some(val),
                b'M' => message = Some(val),
                _ => {}
            }
            at = (end + 1).min(body.len());
        }
        (severity, code, message)
    }

    fn parse_row_desc(body: &[u8]) -> Vec<FieldDesc> {
        let count = i16::from_be_bytes(body[..2].try_into().unwrap()) as usize;
        let mut offset = 2usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let nul = body[offset..].iter().position(|b| *b == 0).unwrap();
            let name = String::from_utf8(body[offset..offset + nul].to_vec()).unwrap();
            offset += nul + 1;
            let table_oid = u32::from_be_bytes(body[offset..offset + 4].try_into().unwrap());
            let attnum = i16::from_be_bytes(body[offset + 4..offset + 6].try_into().unwrap());
            let type_oid = u32::from_be_bytes(body[offset + 6..offset + 10].try_into().unwrap());
            let typlen = i16::from_be_bytes(body[offset + 10..offset + 12].try_into().unwrap());
            let typmod = i32::from_be_bytes(body[offset + 12..offset + 16].try_into().unwrap());
            let format = i16::from_be_bytes(body[offset + 16..offset + 18].try_into().unwrap());
            offset += 18;
            out.push(FieldDesc {
                name,
                table_oid,
                attnum,
                type_oid,
                typlen,
                typmod,
                format,
            });
        }
        assert_eq!(offset, body.len());
        out
    }

    fn parse_data_row(body: &[u8]) -> Vec<Option<Vec<u8>>> {
        let count = i16::from_be_bytes(body[..2].try_into().unwrap()) as usize;
        let mut offset = 2usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let len = i32::from_be_bytes(body[offset..offset + 4].try_into().unwrap());
            offset += 4;
            if len == -1 {
                out.push(None);
            } else {
                let len = usize::try_from(len).unwrap();
                out.push(Some(body[offset..offset + len].to_vec()));
                offset += len;
            }
        }
        assert_eq!(offset, body.len());
        out
    }

    fn send_parse(socket: &mut TcpStream, name: &str, sql: &str, param_oids: &[u32]) {
        let mut body = Vec::new();
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(sql.as_bytes());
        body.push(0);
        body.extend_from_slice(&(param_oids.len() as i16).to_be_bytes());
        for oid in param_oids {
            body.extend_from_slice(&oid.to_be_bytes());
        }
        send(socket, b'P', &body);
    }

    fn send_bind(
        socket: &mut TcpStream,
        portal: &str,
        stmt: &str,
        param_formats: &[i16],
        params: &[Option<&[u8]>],
        result_formats: &[i16],
    ) {
        let mut body = Vec::new();
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        body.extend_from_slice(stmt.as_bytes());
        body.push(0);
        body.extend_from_slice(&(param_formats.len() as i16).to_be_bytes());
        for fmt in param_formats {
            body.extend_from_slice(&fmt.to_be_bytes());
        }
        body.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for param in params {
            match param {
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    body.extend_from_slice(bytes);
                }
            }
        }
        body.extend_from_slice(&(result_formats.len() as i16).to_be_bytes());
        for fmt in result_formats {
            body.extend_from_slice(&fmt.to_be_bytes());
        }
        send(socket, b'B', &body);
    }

    fn send_describe(socket: &mut TcpStream, target: u8, name: &str) {
        let mut body = Vec::with_capacity(1 + name.len() + 1);
        body.push(target);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        send(socket, b'D', &body);
    }

    fn send_execute(socket: &mut TcpStream, portal: &str, max_rows: u32) {
        let mut body = Vec::with_capacity(portal.len() + 5);
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        body.extend_from_slice(&max_rows.to_be_bytes());
        send(socket, b'E', &body);
    }

    fn send_close(socket: &mut TcpStream, target: u8, name: &str) {
        let mut body = Vec::with_capacity(1 + name.len() + 1);
        body.push(target);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        send(socket, b'C', &body);
    }

    fn sync_and_read(socket: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        send(socket, b'S', b"");
        read_until_ready(socket)
    }

    fn terminate(mut socket: TcpStream) {
        send(&mut socket, b'X', b"");
        let mut eof = [0u8; 1];
        assert_eq!(socket.read(&mut eof).unwrap(), 0);
    }

    fn connect_db(addr: SocketAddr, version: u32, db: &str) -> TcpStream {
        let mut socket = TcpStream::connect(addr).unwrap();
        socket.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        socket.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let body = [
            version.to_be_bytes().as_slice(),
            b"user\0root\0database\0",
            db.as_bytes(),
            b"\0\0",
        ]
        .concat();
        socket
            .write_all(&((body.len() + 4) as u32).to_be_bytes())
            .unwrap();
        socket.write_all(&body).unwrap();
        let startup = read_until_ready(&mut socket);
        assert_eq!(
            startup.last(),
            Some(&(b'Z', vec![b'I'])),
            "pg_lifecycle_25: startup failed for version {version:#x}: {startup:?}"
        );
        socket
    }

    fn exec_simple_ok(socket: &mut TcpStream, sql: &str, label: &str) -> Vec<(u8, Vec<u8>)> {
        let msgs = simple_query_large(socket, sql);
        assert!(
            !msgs.iter().any(|m| m.0 == b'E'),
            "pg_lifecycle_25 ({label}): unexpected ErrorResponse: {msgs:?}"
        );
        msgs
    }

    fn assert_bound_error_frame(
        frame: &(u8, Vec<u8>),
        expected_code: &str,
        expected_substr: &str,
        label: &str,
    ) {
        assert_eq!(
            frame.0, b'E',
            "pg_lifecycle_25 ({label}): expected ErrorResponse, got {frame:?}"
        );
        let (sev, code, msg) = parse_error_fields(&frame.1);
        assert_eq!(sev.as_deref(), Some("ERROR"), "pg_lifecycle_25 ({label})");
        assert_eq!(
            code.as_deref(),
            Some(expected_code),
            "pg_lifecycle_25 ({label}): expected SQLSTATE {expected_code}, got {code:?} ({msg:?})"
        );
        let message = msg.unwrap_or_default();
        assert!(
            message.contains(expected_substr),
            "pg_lifecycle_25 ({label}): expected `{expected_substr}` in `{message}`"
        );
        assert!(
            !message.contains(SECRET_SENTINEL),
            "pg_lifecycle_25 ({label}): error message leaked secret payload: `{message}`"
        );
    }

    fn wait_pg_converged(
        service: &PgService,
        expected_active: usize,
        label: &str,
    ) -> PgResultMaterializationSnapshot {
        let deadline = Instant::now() + CONVERGENCE_TIMEOUT;
        loop {
            let snap = service.lifecycle_resource_snapshot();
            let mat = service.result_materialization_snapshot();
            if snap.active == expected_active
                && snap.sockets == expected_active
                && snap.running_workers == expected_active
                && snap.open_contexts == expected_active
                && snap.allocated_connection_ids == expected_active
                && snap.admission.active_unauthenticated_connections == 0
                && snap.admission.active_authenticated_connections == expected_active
                && snap.admission.active_executing_queries == 0
                && snap.admission.active_inflight_commands == 0
                && snap.admission.active_inflight_bytes == 0
                && mat.active_queries == 0
                && mat.active_source_rows_bytes == 0
                && mat.active_encoded_messages_bytes == 0
                && mat.active_copied_slice_bytes == 0
                && mat.active_portal_cached_bytes == 0
                && mat.active_pending_send_bytes == 0
                && mat.active_total_materialized_bytes == 0
            {
                return mat;
            }
            if Instant::now() >= deadline {
                panic!(
                    "pg_lifecycle_25 ({label}): PG resources did not converge to active={expected_active} within {:?}: snap={snap:?}, mat={mat:?}",
                    CONVERGENCE_TIMEOUT
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct OutputBudgetGuard<'a>(&'a PgService);
    impl<'a> OutputBudgetGuard<'a> {
        fn install(service: &'a PgService, budget: PgOutputBoundsBudget) -> Self {
            service.set_output_bounds_budget_for_test(Some(budget));
            assert_eq!(service.output_bounds_budget(), budget);
            Self(service)
        }
    }
    impl Drop for OutputBudgetGuard<'_> {
        fn drop(&mut self) {
            self.0.set_output_bounds_budget_for_test(None);
        }
    }

    let mut verified_subscenarios = 0usize;

    // =========================================================================
    // Section 1: Pure Allocation-Free Size-Calculation & Overflow Boundary Unit
    // Checks (Field / Row / Frame, checked_add / i32 / u32 without 4 GiB alloc)
    // =========================================================================
    {
        assert_eq!(
            PG_FROZEN_OUTPUT_BUDGET_SPEC.policy_version,
            "pg18-lifecycle-task16-v1"
        );
        assert_eq!(
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_field_bytes,
            16 * 1024 * 1024
        );
        assert_eq!(
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_row_bytes,
            32 * 1024 * 1024
        );
        assert_eq!(
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_frame_bytes,
            32 * 1024 * 1024
        );
        let default_budget = PgOutputBoundsBudget::default();
        assert_eq!(
            default_budget.max_output_field_bytes,
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_field_bytes
        );
        assert_eq!(
            default_budget.max_output_row_bytes,
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_row_bytes
        );
        assert_eq!(
            default_budget.max_output_frame_bytes,
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_frame_bytes
        );
        assert!(default_budget.max_output_field_bytes > MAX_MESSAGE);
        assert!(default_budget.max_output_row_bytes > MAX_MESSAGE);
        assert!(default_budget.max_output_frame_bytes > MAX_MESSAGE);

        let huge_budget = PgOutputBoundsBudget {
            max_output_field_bytes: usize::MAX,
            max_output_row_bytes: usize::MAX,
            max_output_frame_bytes: usize::MAX,
        };

        // 1a. Field length boundaries: 0, L-1/L/L+1 (frozen 16 MiB), i32::MAX, i32::MAX+1, usize::MAX.
        let frozen_field = PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_field_bytes;
        assert_eq!(checked_output_field_length(0, frozen_field).unwrap(), 0);
        assert_eq!(
            checked_output_field_length(frozen_field - 1, frozen_field).unwrap(),
            (frozen_field - 1) as i32
        );
        assert_eq!(
            checked_output_field_length(frozen_field, frozen_field).unwrap(),
            frozen_field as i32
        );
        let err_field_plus = checked_output_field_length(frozen_field + 1, frozen_field).unwrap_err();
        assert_eq!(err_field_plus.kind(), io::ErrorKind::InvalidData);
        assert_eq!(output_bound_error_kind(&err_field_plus), Some(PgOutputBoundKind::Field));
        assert_eq!(encoding_sqlstate(&err_field_plus), "54000");

        let i32_max = i32::MAX as usize;
        assert_eq!(
            checked_output_field_length(i32_max, usize::MAX).unwrap(),
            i32::MAX
        );
        let err_i32_overflow = checked_output_field_length(i32_max + 1, usize::MAX).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_i32_overflow), Some(PgOutputBoundKind::Field));
        assert_eq!(encoding_sqlstate(&err_i32_overflow), "54000");
        let err_field_usize_max = checked_output_field_length(usize::MAX, usize::MAX).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_field_usize_max), Some(PgOutputBoundKind::Field));
        assert_eq!(encoding_sqlstate(&err_field_usize_max), "54000");

        // 1b. Text bytea hex expansion (`2 + 2 * raw_len`) checked_mul / checked_add / i32 overflow.
        assert_eq!(checked_output_bytea_text_field_length(0, 10).unwrap(), (2, 2));
        assert_eq!(checked_output_bytea_text_field_length(4, 10).unwrap(), (10, 10));
        let err_bytea_over = checked_output_bytea_text_field_length(5, 10).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_bytea_over), Some(PgOutputBoundKind::Field));
        assert_eq!(encoding_sqlstate(&err_bytea_over), "54000");
        for overflow_raw in [
            i32_max / 2,         // 2 * 1_073_741_823 + 2 == 2_147_483_648 == i32::MAX + 1
            usize::MAX / 2,      // checked_add(2) overflow
            usize::MAX / 2 + 1,  // checked_mul(2) overflow
            usize::MAX,
        ] {
            let err = checked_output_bytea_text_field_length(overflow_raw, usize::MAX).unwrap_err();
            assert_eq!(output_bound_error_kind(&err), Some(PgOutputBoundKind::Field));
            assert_eq!(encoding_sqlstate(&err), "54000");
        }
        verified_subscenarios += 1;

        // 1c. Single wire-frame payload length: 0, L-1/L/L+1 (frozen 32 MiB), u32::MAX-4 / u32::MAX-3, usize::MAX.
        let frozen_frame = PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_frame_bytes;
        assert_eq!(checked_output_frame_wire_length(0, frozen_frame).unwrap(), 4);
        assert_eq!(
            checked_output_frame_wire_length(frozen_frame - 1, frozen_frame).unwrap(),
            (frozen_frame - 1 + 4) as u32
        );
        assert_eq!(
            checked_output_frame_wire_length(frozen_frame, frozen_frame).unwrap(),
            (frozen_frame + 4) as u32
        );
        let err_frame_plus = checked_output_frame_wire_length(frozen_frame + 1, frozen_frame).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_frame_plus), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_frame_plus), "54000");

        let max_u32_body = (u32::MAX as usize) - 4;
        assert_eq!(
            checked_output_frame_wire_length(max_u32_body, usize::MAX).unwrap(),
            u32::MAX
        );
        for overflow_body in [
            max_u32_body + 1, // body + 4 == u32::MAX + 1 (u32 overflow, ~4 GiB without alloc)
            usize::MAX - 5,
            usize::MAX - 4,   // checked_add(5) overflow
            usize::MAX - 3,   // checked_add(4) overflow
            usize::MAX,
        ] {
            let err = checked_output_frame_wire_length(overflow_body, usize::MAX).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(output_bound_error_kind(&err), Some(PgOutputBoundKind::Frame));
            assert_eq!(encoding_sqlstate(&err), "54000");
        }
        verified_subscenarios += 1;

        // 1d. Row base & incremental field accumulation (NULL, empty, multi-col, checked_add, u32 overflow).
        let row_budget = PgOutputBoundsBudget {
            max_output_field_bytes: 64,
            max_output_row_bytes: 30,
            max_output_frame_bytes: 64,
        };
        // 3 all-NULL columns: base = 2 + 4*3 = 14 bytes, wire_len = 18.
        assert_eq!(
            checked_output_row_total_bytes(&[None, None, None], row_budget).unwrap(),
            (14, 18)
        );
        // Mixed NULL + empty + non-empty crossing 29 / 30 / 31.
        assert_eq!(
            checked_output_row_total_bytes(&[None, Some(0), Some(15)], row_budget).unwrap(),
            (29, 33)
        );
        assert_eq!(
            checked_output_row_total_bytes(&[None, Some(0), Some(16)], row_budget).unwrap(),
            (30, 34)
        );
        let err_row_plus =
            checked_output_row_total_bytes(&[None, Some(0), Some(17)], row_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_row_plus), Some(PgOutputBoundKind::Row));
        assert_eq!(encoding_sqlstate(&err_row_plus), "54000");

        // All-NULL row exceeding tight row budget (3 cols => 14 bytes vs max_row = 13).
        let tiny_row_budget = PgOutputBoundsBudget {
            max_output_field_bytes: 64,
            max_output_row_bytes: 13,
            max_output_frame_bytes: 64,
        };
        let err_all_null_base = checked_output_row_base_bytes(3, tiny_row_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_all_null_base), Some(PgOutputBoundKind::Row));
        assert_eq!(encoding_sqlstate(&err_all_null_base), "54000");

        // Overflow checks without allocating 4 GiB:
        // - Two i32::MAX fields sum to 2 + 8 + 2*i32::MAX > u32::MAX - 4 -> Frame u32 overflow!
        let err_row_u32 =
            checked_output_row_total_bytes(&[Some(i32_max), Some(i32_max)], huge_budget)
                .unwrap_err();
        assert_eq!(output_bound_error_kind(&err_row_u32), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_row_u32), "54000");

        // - Exact u32::MAX - 4 boundary in incremental row accumulation:
        assert_eq!(
            checked_output_row_add_field(max_u32_body - 6, Some(6), huge_budget).unwrap(),
            max_u32_body
        );
        let err_inc_u32 =
            checked_output_row_add_field(max_u32_body - 6, Some(7), huge_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_inc_u32), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_inc_u32), "54000");

        // - usize checked_add overflow in incremental row accumulation:
        let err_inc_add =
            checked_output_row_add_field(usize::MAX - 5, Some(6), huge_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_inc_add), Some(PgOutputBoundKind::Row));
        assert_eq!(encoding_sqlstate(&err_inc_add), "54000");

        // - Column count > i16::MAX rejected before multiplying:
        assert!(checked_output_row_base_bytes((i16::MAX as usize) + 1, huge_budget).is_err());

        // 1e. RowDescription (`'T'`) size calculation and u32/usize overflow without allocation.
        let desc_budget = PgOutputBoundsBudget {
            max_output_field_bytes: 256,
            max_output_row_bytes: 256,
            max_output_frame_bytes: 40,
        };
        // 1 col of name len 18 => 2 + 18 + 19 = 39 (L-1), 19 => 40 (L), 20 => 41 (L+1).
        assert_eq!(
            checked_output_row_description_bytes(&[18], desc_budget).unwrap(),
            (39, 43)
        );
        assert_eq!(
            checked_output_row_description_bytes(&[19], desc_budget).unwrap(),
            (40, 44)
        );
        let err_desc_plus = checked_output_row_description_bytes(&[20], desc_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_desc_plus), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_desc_plus), "54000");

        // Exact u32::MAX - 4 boundary on RowDescription: 2 + (max_u32_body - 21) + 19 == max_u32_body.
        assert_eq!(
            checked_output_row_description_bytes(&[max_u32_body - 21], huge_budget).unwrap(),
            (max_u32_body, u32::MAX)
        );
        let err_desc_u32 =
            checked_output_row_description_bytes(&[max_u32_body - 20], huge_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_desc_u32), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_desc_u32), "54000");
        let err_desc_add =
            checked_output_row_description_bytes(&[usize::MAX - 18], huge_budget).unwrap_err();
        assert_eq!(output_bound_error_kind(&err_desc_add), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_desc_add), "54000");

        // 1f. Direct write_message_with_max_frame_bytes writes 0 bytes on L+1 rejection.
        let mut sink = Vec::new();
        write_message_with_max_frame_bytes(&mut sink, b'D', &[0x41; 7], 8).unwrap();
        assert_eq!(sink.len(), 12);
        sink.clear();
        write_message_with_max_frame_bytes(&mut sink, b'D', &[0x41; 8], 8).unwrap();
        assert_eq!(sink.len(), 13);
        sink.clear();
        let err_write =
            write_message_with_max_frame_bytes(&mut sink, b'D', &[0x41; 9], 8).unwrap_err();
        assert_eq!(err_write.kind(), io::ErrorKind::InvalidData);
        assert_eq!(output_bound_error_kind(&err_write), Some(PgOutputBoundKind::Frame));
        assert_eq!(encoding_sqlstate(&err_write), "54000");
        assert!(
            sink.is_empty(),
            "pg_lifecycle_25: rejected frame must write 0 bytes to sink"
        );

        // 1g. Direct encoder check: bytea hex expansion vs binary format and secret non-leakage.
        let bytea_col = ColumnInfo {
            schema: String::new(),
            table: String::new(),
            org_table: String::new(),
            name: "b".into(),
            org_name: String::new(),
            charset: 63,
            column_length: 0,
            column_type: 252,
            flags: 0,
            decimals: 0,
            default_value: None,
        };
        let bytea_native = NativeType {
            code: 252,
            flags: 0,
            length: -1,
            decimal: 0,
            postgresql_text_oid: None,
            postgresql_array_element: None,
            postgresql_record_fields: None,
        };
        let bytea_budget = PgOutputBoundsBudget {
            max_output_field_bytes: 10,
            max_output_row_bytes: 64,
            max_output_frame_bytes: 64,
        };
        // 4 raw bytes => text `\x01020304` (10 bytes == L): OK in both text & binary.
        let bytea_4 = QueryResult {
            columns: vec![bytea_col.clone()],
            rows: vec![vec![Value::Bytes(vec![1, 2, 3, 4])]],
            native_types: vec![bytea_native.clone()],
            ..QueryResult::default()
        };
        assert!(
            encode_formats_interval_with_budget(
                &bytea_4,
                "SELECT",
                &[0],
                Default::default(),
                bytea_budget,
                None,
            )
            .is_ok()
        );
        // 5 raw bytes => text `\x...` (12 bytes > 10): rejected in text, accepted in binary (5 <= 10)!
        let bytea_5 = QueryResult {
            columns: vec![bytea_col],
            rows: vec![vec![Value::Bytes(vec![1, 2, 3, 4, 5])]],
            native_types: vec![bytea_native],
            ..QueryResult::default()
        };
        let err_bytea_text = encode_formats_interval_with_budget(
            &bytea_5,
            "SELECT",
            &[0],
            Default::default(),
            bytea_budget,
            None,
        )
        .unwrap_err();
        assert_eq!(output_bound_error_kind(&err_bytea_text), Some(PgOutputBoundKind::Field));
        assert_eq!(encoding_sqlstate(&err_bytea_text), "54000");
        assert!(
            encode_formats_interval_with_budget(
                &bytea_5,
                "SELECT",
                &[1],
                Default::default(),
                bytea_budget,
                None,
            )
            .is_ok()
        );
        verified_subscenarios += 1;
    }

    // =========================================================================
    // Section 2: Real Dual-Listener Canonical Server Setup (PG + MySQL)
    // =========================================================================
    let (domain, native) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let server = start_client_server(domain.clone(), Some(0));
    struct CloseServer<'a>(&'a crate::server::Server);
    impl Drop for CloseServer<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _close = CloseServer(&server);
    let pg_addr = server.postgres_listener_addr().unwrap();
    let mysql_addr = server.listener_addr().unwrap();
    let service = server.postgres_service_for_test();
    assert_eq!(service.output_bounds_budget(), PgOutputBoundsBudget::default());

    let db = format!(
        "pg_lifecycle_25_db_{}_{}",
        std::process::id(),
        pg_addr.port()
    );
    native.execute(&format!("CREATE DATABASE {db}")).unwrap();

    struct Cleanup<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let _cleanup = Cleanup(|| {
        service.set_output_bounds_budget_for_test(None);
        server.close();
        let drop_db = native.execute(&format!("DROP DATABASE IF EXISTS {db}"));
        if !std::thread::panicking() {
            drop_db.unwrap();
            assert!(service.is_stopped_for_test());
            assert!(server.is_shutdown());
            let snap = service.lifecycle_resource_snapshot();
            let mat = service.result_materialization_snapshot();
            assert_eq!(snap.active, 0);
            assert_eq!(snap.sockets, 0);
            assert_eq!(snap.workers, 0);
            assert_eq!(snap.running_workers, 0);
            assert_eq!(snap.open_contexts, 0);
            assert_eq!(snap.allocated_connection_ids, 0);
            assert_eq!(snap.objects.active_statements, 0);
            assert_eq!(snap.objects.active_portals, 0);
            assert_eq!(snap.objects.active_total_object_bytes, 0);
            assert_eq!(snap.admission.active_unauthenticated_connections, 0);
            assert_eq!(snap.admission.active_authenticated_connections, 0);
            assert_eq!(snap.admission.active_executing_queries, 0);
            assert_eq!(snap.admission.active_inflight_commands, 0);
            assert_eq!(snap.admission.active_inflight_bytes, 0);
            assert_eq!(mat.active_queries, 0);
            assert_eq!(mat.active_source_rows_bytes, 0);
            assert_eq!(mat.active_encoded_messages_bytes, 0);
            assert_eq!(mat.active_copied_slice_bytes, 0);
            assert_eq!(mat.active_portal_cached_bytes, 0);
            assert_eq!(mat.active_pending_send_bytes, 0);
            assert_eq!(mat.active_total_materialized_bytes, 0);
            assert!(
                TcpStream::connect_timeout(&pg_addr, Duration::from_secs(1)).is_err(),
                "pg_lifecycle_25: PG listener remained open after shutdown"
            );
            assert!(
                TcpStream::connect_timeout(&mysql_addr, Duration::from_secs(1)).is_err(),
                "pg_lifecycle_25: MySQL listener remained open after shutdown"
            );
        }
    });

    wait_pg_converged(&service, 0, "initial_zero_baseline");

    // Seed real fixture table with values, NULL, empty string, and multibyte UTF-8.
    {
        let mut setup = connect_db(pg_addr, PROTOCOL_VERSION, &db);
        exec_simple_ok(
            &mut setup,
            &format!("CREATE TABLE public.{TABLE} (id INT PRIMARY KEY, v TEXT)"),
            "create_table",
        );
        send_parse(
            &mut setup,
            "s_seed",
            &format!("INSERT INTO public.{TABLE} (id, v) VALUES ($1, $2)"),
            &[23, 25],
        );
        assert_eq!(
            sync_and_read(&mut setup),
            vec![(b'1', vec![]), (b'Z', vec![b'I'])]
        );
        for (id, v) in [
            ("1", Some("alpha")),
            ("2", None),
            ("3", Some("")),
            ("4", Some("中文-café-😀")),
        ] {
            send_bind(
                &mut setup,
                "",
                "s_seed",
                &[],
                &[Some(id.as_bytes()), v.map(str::as_bytes)],
                &[],
            );
            send_execute(&mut setup, "", 0);
            assert_eq!(
                sync_and_read(&mut setup),
                vec![
                    (b'2', vec![]),
                    (b'C', b"INSERT 0 1\0".to_vec()),
                    (b'Z', vec![b'I']),
                ]
            );
        }
        send_close(&mut setup, b'S', "s_seed");
        assert_eq!(
            sync_and_read(&mut setup),
            vec![(b'3', vec![]), (b'Z', vec![b'I'])]
        );
        terminate(setup);
    }
    wait_pg_converged(&service, 0, "after_seed");

    let expected_s0: Vec<Vec<Option<Vec<u8>>>> = vec![
        vec![Some(b"1".to_vec()), Some(b"alpha".to_vec())],
        vec![Some(b"2".to_vec()), None],
        vec![Some(b"3".to_vec()), Some(Vec::new())],
        vec![Some(b"4".to_vec()), Some("中文-café-😀".as_bytes().to_vec())],
    ];
    let select_s0_pg = format!("SELECT id, v FROM public.{TABLE} ORDER BY id");
    let select_s0_mysql = format!("SELECT id, v FROM {db}.{TABLE} ORDER BY id");

    let mut observer_pg = connect_db(pg_addr, PROTOCOL_VERSION, &db);
    let mut observer_mysql = TcpStream::connect(mysql_addr).unwrap();
    observer_mysql.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    observer_mysql.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    mysql_handshake(&mut observer_mysql);

    let assert_observers_s0 =
        |pg_b: &mut TcpStream, my_m: &mut TcpStream, label: &str| {
            let msgs = exec_simple_ok(pg_b, &select_s0_pg, label);
            let rows: Vec<Vec<Option<Vec<u8>>>> = msgs
                .iter()
                .filter(|m| m.0 == b'D')
                .map(|m| parse_data_row(&m.1))
                .collect();
            assert_eq!(rows, expected_s0, "pg_lifecycle_25 ({label}): PG B diverged from S0");
            assert_eq!(
                mysql_query(my_m, &select_s0_mysql),
                expected_s0,
                "pg_lifecycle_25 ({label}): MySQL M diverged from S0"
            );
        };
    assert_observers_s0(&mut observer_pg, &mut observer_mysql, "baseline_s0");

    // =========================================================================
    // Section 3: Input MAX_MESSAGE (1 MiB) Does NOT Replace Output Policy
    // (Real wire: > MAX_MESSAGE single field/row/frame succeeds under default
    //  PG_FROZEN_OUTPUT_BUDGET_SPEC in both Simple Q and Extended Execute)
    // =========================================================================
    {
        service.reset_result_materialization_peaks_for_test();
        let over_input_len = MAX_MESSAGE + 1; // 1,048,577 bytes > 1 MiB input frame limit
        let expected_big = vec![b'a'; over_input_len];
        let sql_big = format!("SELECT repeat('a', {over_input_len})::text AS big_out");

        let mut conn = connect_db(pg_addr, PROTOCOL_VERSION, &db);
        // Simple Query Q
        let q_msgs = exec_simple_ok(&mut conn, &sql_big, "output_gt_max_message_simple");
        assert_eq!(
            q_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'T', b'D', b'C', b'Z']
        );
        let q_desc = parse_row_desc(&q_msgs[0].1);
        assert_eq!(q_desc.len(), 1);
        assert_eq!(q_desc[0].type_oid, 25);
        assert_eq!(q_msgs[1].1.len(), 2 + 4 + over_input_len);
        assert_eq!(parse_data_row(&q_msgs[1].1), vec![Some(expected_big.clone())]);
        assert_eq!(q_msgs[2].1, b"SELECT 1\0");
        assert_eq!(q_msgs[3].1, vec![b'I']);

        // Extended Query Execute (text format 0 and binary format 1)
        send_parse(&mut conn, "s_big", &sql_big, &[]);
        assert_eq!(
            sync_and_read(&mut conn),
            vec![(b'1', vec![]), (b'Z', vec![b'I'])]
        );
        for fmt in [0i16, 1i16] {
            send_bind(&mut conn, "", "s_big", &[], &[], &[fmt]);
            send_execute(&mut conn, "", 0);
            let ext_msgs = sync_and_read(&mut conn);
            assert_eq!(
                ext_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'2', b'D', b'C', b'Z'],
                "pg_lifecycle_25: >MAX_MESSAGE Extended fmt={fmt}"
            );
            assert_eq!(ext_msgs[1].1.len(), 2 + 4 + over_input_len);
            assert_eq!(parse_data_row(&ext_msgs[1].1), vec![Some(expected_big.clone())]);
            assert_eq!(ext_msgs[2].1, b"SELECT 1\0");
            assert_eq!(ext_msgs[3].1, vec![b'I']);
        }
        send_close(&mut conn, b'S', "s_big");
        assert_eq!(
            sync_and_read(&mut conn),
            vec![(b'3', vec![]), (b'Z', vec![b'I'])]
        );

        let mat = service.result_materialization_snapshot();
        assert!(
            mat.peak_output_field_bytes >= over_input_len,
            "pg_lifecycle_25: expected peak_output_field_bytes >= {over_input_len}, got {mat:?}"
        );
        assert!(
            mat.peak_output_row_bytes >= 6 + over_input_len,
            "pg_lifecycle_25: expected peak_output_row_bytes >= {}, got {mat:?}",
            6 + over_input_len
        );
        assert!(
            mat.peak_output_frame_bytes >= 6 + over_input_len,
            "pg_lifecycle_25: expected peak_output_frame_bytes >= {}, got {mat:?}",
            6 + over_input_len
        );
        assert_eq!(mat.total_rejected_output_field_budget, 0);
        assert_eq!(mat.total_rejected_output_row_budget, 0);
        assert_eq!(mat.total_rejected_output_frame_budget, 0);

        terminate(conn);
        wait_pg_converged(&service, 1, "after_output_gt_max_message");
        assert_observers_s0(&mut observer_pg, &mut observer_mysql, "after_output_gt_max_message");
        verified_subscenarios += 1;
    }

    // =========================================================================
    // Sections 4, 5, 6, 7: Real-Wire Field / Row / Frame Bounds (L-1 / L / L+1,
    // NULL, empty, multibyte UTF-8, bytea text vs binary, Simple Q & Extended,
    // I and T -> E -> 25P02 -> ROLLBACK -> I) across Protocol 3.0 and 3.2
    // =========================================================================
    for (proto_label, version) in [("v30", PROTOCOL_VERSION_30), ("v32", PROTOCOL_VERSION)] {
        let mut conn = connect_db(pg_addr, version, &db);

        // ---------------------------------------------------------------------
        // Section 4: Field Bound L-1 / L / L+1 (ASCII, NULL, empty, UTF-8, bytea)
        // ---------------------------------------------------------------------
        {
            const FIELD_L: usize = 64;
            let _guard = OutputBudgetGuard::install(
                &service,
                PgOutputBoundsBudget {
                    max_output_field_bytes: FIELD_L,
                    max_output_row_bytes: 256,
                    max_output_frame_bytes: 256,
                },
            );
            service.reset_result_materialization_peaks_for_test();

            // NULL and empty string always pass field bound.
            let null_empty = exec_simple_ok(
                &mut conn,
                "SELECT NULL::text AS n, ''::text AS e",
                &format!("{proto_label}/field_null_empty"),
            );
            assert_eq!(
                null_empty.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'T', b'D', b'C', b'Z']
            );
            assert_eq!(
                parse_data_row(&null_empty[1].1),
                vec![None, Some(Vec::new())]
            );

            // ASCII L-1 (63) and L (64) succeed; L+1 (65, containing secret sentinel) rejects pre-T.
            let ascii_l_minus_1 = "a".repeat(FIELD_L - 1);
            let ascii_l = "b".repeat(FIELD_L);
            let ascii_l_plus_1 = format!(
                "{SECRET_SENTINEL}{}",
                "c".repeat(FIELD_L + 1 - SECRET_SENTINEL.len())
            );
            assert_eq!(ascii_l_plus_1.len(), FIELD_L + 1);

            for (case_label, val) in [
                ("ascii_l_minus_1", ascii_l_minus_1.as_str()),
                ("ascii_l", ascii_l.as_str()),
            ] {
                let sql = format!("SELECT '{val}'::text AS v");
                let msgs = exec_simple_ok(&mut conn, &sql, &format!("{proto_label}/{case_label}"));
                assert_eq!(
                    msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'T', b'D', b'C', b'Z']
                );
                assert_eq!(
                    parse_data_row(&msgs[1].1),
                    vec![Some(val.as_bytes().to_vec())]
                );
            }

            // Multibyte UTF-8: '中' is 3 bytes (21 * 3 = 63 = L-1; + 'a' = 64 = L; + 'ab' = 65 = L+1),
            // '😀' is 4 bytes (16 * 4 = 64 = L; + 'a' = 65 = L+1).
            let utf8_3b_l_minus_1 = "中".repeat(21);
            let utf8_3b_l = format!("{}a", "中".repeat(21));
            let utf8_3b_l_plus_1 = format!("{}ab", "中".repeat(21));
            let utf8_4b_l = "😀".repeat(16);
            let utf8_4b_l_plus_1 = format!("{}a", "😀".repeat(16));
            assert_eq!(utf8_3b_l_minus_1.len(), 63);
            assert_eq!(utf8_3b_l.len(), 64);
            assert_eq!(utf8_3b_l_plus_1.len(), 65);
            assert_eq!(utf8_4b_l.len(), 64);
            assert_eq!(utf8_4b_l_plus_1.len(), 65);

            for (case_label, val) in [
                ("utf8_3b_l_minus_1", utf8_3b_l_minus_1.as_str()),
                ("utf8_3b_l", utf8_3b_l.as_str()),
                ("utf8_4b_l", utf8_4b_l.as_str()),
            ] {
                let sql = format!("SELECT '{val}'::text AS v");
                let msgs = exec_simple_ok(&mut conn, &sql, &format!("{proto_label}/{case_label}"));
                assert_eq!(
                    msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'T', b'D', b'C', b'Z']
                );
                assert_eq!(
                    parse_data_row(&msgs[1].1),
                    vec![Some(val.as_bytes().to_vec())]
                );
            }

            let snap_before_reject = service.result_materialization_snapshot();
            assert_eq!(snap_before_reject.peak_output_field_bytes, FIELD_L);
            assert_eq!(snap_before_reject.total_rejected_output_field_budget, 0);

            // Simple Query Q rejections (ASCII L+1, 3-byte UTF-8 L+1, 4-byte UTF-8 L+1):
            // Must reject BEFORE writing T, D, or C, with SQLSTATE 54000 and Z('I').
            for (case_label, val) in [
                ("ascii_l_plus_1_q", ascii_l_plus_1.as_str()),
                ("utf8_3b_l_plus_1_q", utf8_3b_l_plus_1.as_str()),
                ("utf8_4b_l_plus_1_q", utf8_4b_l_plus_1.as_str()),
            ] {
                let sql = format!("SELECT '{val}'::text AS v");
                let msgs = simple_query_large(&mut conn, &sql);
                assert_eq!(
                    msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'E', b'Z'],
                    "pg_lifecycle_25 ({proto_label}/{case_label}): must reject before T/D/C: {msgs:?}"
                );
                assert_bound_error_frame(
                    &msgs[0],
                    "54000",
                    "output field exceeds maximum byte budget",
                    &format!("{proto_label}/{case_label}"),
                );
                assert_eq!(msgs[1].1, vec![b'I']);
            }

            // Extended Query field bound (text & binary format) + bytea hex expansion vs binary!
            send_parse(&mut conn, "s_txt25", "SELECT $1::text AS v", &[25]);
            send_parse(&mut conn, "s_bin25", "SELECT $1::bytea AS b", &[17]);
            assert_eq!(
                sync_and_read(&mut conn),
                vec![(b'1', vec![]), (b'1', vec![]), (b'Z', vec![b'I'])]
            );
            for fmt in [0i16, 1i16] {
                // Legal L (64 bytes) passes
                send_bind(
                    &mut conn,
                    "",
                    "s_txt25",
                    &[0],
                    &[Some(utf8_3b_l.as_bytes())],
                    &[fmt],
                );
                send_execute(&mut conn, "", 0);
                let ok = sync_and_read(&mut conn);
                assert_eq!(
                    ok.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'2', b'D', b'C', b'Z']
                );
                assert_eq!(
                    parse_data_row(&ok[1].1),
                    vec![Some(utf8_3b_l.as_bytes().to_vec())]
                );

                // Illegal L+1 (65 bytes) rejects with 54000, NO D, NO C, recovers at Sync -> Z('I')
                send_bind(
                    &mut conn,
                    "",
                    "s_txt25",
                    &[0],
                    &[Some(ascii_l_plus_1.as_bytes())],
                    &[fmt],
                );
                send_execute(&mut conn, "", 0);
                let rej = sync_and_read(&mut conn);
                assert_eq!(
                    rej.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'2', b'E', b'Z'],
                    "pg_lifecycle_25 ({proto_label}/ext_field_fmt{fmt}): {rej:?}"
                );
                assert_bound_error_frame(
                    &rej[1],
                    "54000",
                    "output field exceeds maximum byte budget",
                    &format!("{proto_label}/ext_field_fmt{fmt}"),
                );
                assert_eq!(rej[2].1, vec![b'I']);
            }

            // Bytea hex expansion: 31 raw bytes => text `\x` + 62 = 64 (L, OK);
            // 32 raw bytes => text `\x` + 64 = 66 (> L, REJECTED in text, OK in binary 32 <= 64!).
            let raw_31 = vec![0xABu8; 31];
            let raw_32 = vec![0xCDu8; 32];
            send_bind(&mut conn, "", "s_bin25", &[1], &[Some(&raw_31)], &[0]);
            send_execute(&mut conn, "", 0);
            let b31_txt = sync_and_read(&mut conn);
            assert_eq!(
                b31_txt.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'2', b'D', b'C', b'Z']
            );
            let b31_val = parse_data_row(&b31_txt[1].1)[0].clone().unwrap();
            assert_eq!(b31_val.len(), FIELD_L);

            send_bind(&mut conn, "", "s_bin25", &[1], &[Some(&raw_32)], &[0]);
            send_execute(&mut conn, "", 0);
            let b32_txt_rej = sync_and_read(&mut conn);
            assert_eq!(
                b32_txt_rej.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'2', b'E', b'Z']
            );
            assert_bound_error_frame(
                &b32_txt_rej[1],
                "54000",
                "output field exceeds maximum byte budget",
                &format!("{proto_label}/bytea_32_text_reject"),
            );

            send_bind(&mut conn, "", "s_bin25", &[1], &[Some(&raw_32)], &[1]);
            send_execute(&mut conn, "", 0);
            let b32_bin_ok = sync_and_read(&mut conn);
            assert_eq!(
                b32_bin_ok.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'2', b'D', b'C', b'Z']
            );
            assert_eq!(parse_data_row(&b32_bin_ok[1].1), vec![Some(raw_32)]);

            send_close(&mut conn, b'S', "s_txt25");
            send_close(&mut conn, b'S', "s_bin25");
            assert_eq!(
                sync_and_read(&mut conn),
                vec![(b'3', vec![]), (b'3', vec![]), (b'Z', vec![b'I'])]
            );

            let snap_after = service.result_materialization_snapshot();
            assert_eq!(snap_after.peak_output_field_bytes, FIELD_L);
            assert!(snap_after.total_rejected_output_field_budget >= 6);
            assert_eq!(snap_after.total_rejected_output_row_budget, 0);
            assert_eq!(snap_after.total_rejected_output_frame_budget, 0);
            verified_subscenarios += 1;
        }

        // ---------------------------------------------------------------------
        // Section 5: Row Bound L-1 / L / L+1 (multi-column & NULL header overhead)
        // ---------------------------------------------------------------------
        {
            const ROW_L: usize = 96;
            let _guard = OutputBudgetGuard::install(
                &service,
                PgOutputBoundsBudget {
                    max_output_field_bytes: 64,
                    max_output_row_bytes: ROW_L,
                    max_output_frame_bytes: 256,
                },
            );
            service.reset_result_materialization_peaks_for_test();

            // 2 text columns: base = 2 + 4*2 = 10 bytes.
            // (43, 42) => 95 (L-1), (43, 43) => 96 (L), (43, 44) => 97 (L+1).
            let c1 = "x".repeat(43);
            let c2_m1 = "y".repeat(42);
            let c2_l = "y".repeat(43);
            let c2_p1 = format!("{SECRET_SENTINEL}{}", "z".repeat(44 - SECRET_SENTINEL.len()));
            assert_eq!(c2_p1.len(), 44);

            for (label, b_val, want_len) in [
                ("row_l_minus_1", c2_m1.as_str(), ROW_L - 1),
                ("row_l", c2_l.as_str(), ROW_L),
            ] {
                let sql = format!("SELECT '{c1}'::text AS c1, '{b_val}'::text AS c2");
                let msgs = exec_simple_ok(&mut conn, &sql, &format!("{proto_label}/{label}"));
                assert_eq!(
                    msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'T', b'D', b'C', b'Z']
                );
                assert_eq!(msgs[1].1.len(), want_len);
                assert_eq!(
                    parse_data_row(&msgs[1].1),
                    vec![Some(c1.as_bytes().to_vec()), Some(b_val.as_bytes().to_vec())]
                );
            }

            let row_rej_q = simple_query_large(
                &mut conn,
                &format!("SELECT '{c1}'::text AS c1, '{c2_p1}'::text AS c2"),
            );
            assert_eq!(
                row_rej_q.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z']
            );
            assert_bound_error_frame(
                &row_rej_q[0],
                "54000",
                "output row exceeds maximum byte budget",
                &format!("{proto_label}/row_l_plus_1_q"),
            );
            assert_eq!(row_rej_q[1].1, vec![b'I']);

            // 3 columns with NULL middle column: base = 2 + 4*3 = 14 bytes!
            // (43, NULL, 39) => 14 + 43 + 0 + 39 = 96 (L, OK);
            // (43, NULL, 40) => 14 + 43 + 0 + 40 = 97 (L+1, REJECTED!).
            let c3_ok = "m".repeat(39);
            let c3_over = "m".repeat(40);
            let null_row_ok = exec_simple_ok(
                &mut conn,
                &format!("SELECT '{c1}'::text AS a, NULL::text AS b, '{c3_ok}'::text AS c"),
                &format!("{proto_label}/row_with_null_l"),
            );
            assert_eq!(null_row_ok[1].1.len(), ROW_L);
            assert_eq!(
                parse_data_row(&null_row_ok[1].1),
                vec![
                    Some(c1.as_bytes().to_vec()),
                    None,
                    Some(c3_ok.as_bytes().to_vec()),
                ]
            );
            let null_row_rej = simple_query_large(
                &mut conn,
                &format!("SELECT '{c1}'::text AS a, NULL::text AS b, '{c3_over}'::text AS c"),
            );
            assert_eq!(
                null_row_rej.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z']
            );
            assert_bound_error_frame(
                &null_row_rej[0],
                "54000",
                "output row exceeds maximum byte budget",
                &format!("{proto_label}/row_with_null_l_plus_1"),
            );

            // Extended Query row bound rejection (no D/C, recovers at Sync).
            send_parse(
                &mut conn,
                "s_row25",
                "SELECT $1::text AS c1, $2::text AS c2",
                &[25, 25],
            );
            send_bind(
                &mut conn,
                "",
                "s_row25",
                &[0, 0],
                &[Some(c1.as_bytes()), Some(c2_p1.as_bytes())],
                &[0, 0],
            );
            send_execute(&mut conn, "", 0);
            let row_rej_ext = sync_and_read(&mut conn);
            assert_eq!(
                row_rej_ext.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'1', b'2', b'E', b'Z']
            );
            assert_bound_error_frame(
                &row_rej_ext[2],
                "54000",
                "output row exceeds maximum byte budget",
                &format!("{proto_label}/row_l_plus_1_ext"),
            );
            send_close(&mut conn, b'S', "s_row25");
            assert_eq!(
                sync_and_read(&mut conn),
                vec![(b'3', vec![]), (b'Z', vec![b'I'])]
            );

            let snap_row = service.result_materialization_snapshot();
            assert_eq!(snap_row.peak_output_row_bytes, ROW_L);
            assert_eq!(snap_row.total_rejected_output_field_budget, 0);
            assert!(snap_row.total_rejected_output_row_budget >= 3);
            assert_eq!(snap_row.total_rejected_output_frame_budget, 0);
            verified_subscenarios += 1;
        }

        // ---------------------------------------------------------------------
        // Section 6: Frame Bound L-1 / L / L+1 Independently of Row Bound
        // (Both DataRow 'D' and RowDescription 'T' on Simple Q & Extended)
        // ---------------------------------------------------------------------
        {
            const FRAME_L: usize = 80;
            let _guard = OutputBudgetGuard::install(
                &service,
                PgOutputBoundsBudget {
                    max_output_field_bytes: 256,
                    max_output_row_bytes: 256,
                    max_output_frame_bytes: FRAME_L,
                },
            );
            service.reset_result_materialization_peaks_for_test();

            // 6a. DataRow 'D' frame: 1 col `v` => D body = 2 + 4 + field_len = 6 + field_len.
            // field_len 73 => 79 (L-1), 74 => 80 (L), 75 => 81 (L+1).
            let f_m1 = "f".repeat(73);
            let f_l = "f".repeat(74);
            let f_p1 = format!("{SECRET_SENTINEL}{}", "f".repeat(75 - SECRET_SENTINEL.len()));
            for (label, val, want_body) in [
                ("frame_d_l_minus_1", f_m1.as_str(), FRAME_L - 1),
                ("frame_d_l", f_l.as_str(), FRAME_L),
            ] {
                let msgs = exec_simple_ok(
                    &mut conn,
                    &format!("SELECT '{val}'::text AS v"),
                    &format!("{proto_label}/{label}"),
                );
                assert_eq!(
                    msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'T', b'D', b'C', b'Z']
                );
                assert_eq!(msgs[1].1.len(), want_body);
            }
            let frame_d_rej = simple_query_large(
                &mut conn,
                &format!("SELECT '{f_p1}'::text AS v"),
            );
            assert_eq!(
                frame_d_rej.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z']
            );
            assert_bound_error_frame(
                &frame_d_rej[0],
                "54000",
                "output frame exceeds maximum byte budget",
                &format!("{proto_label}/frame_d_l_plus_1"),
            );

            // 6b. RowDescription 'T' frame: 1 col alias of len k => T body = 2 + k + 19 = 21 + k.
            // k = 58 => 79 (L-1), k = 59 => 80 (L), k = 60 => 81 (L+1).
            let alias_m1 = "a".repeat(58);
            let alias_l = "b".repeat(59);
            let alias_p1 = "c".repeat(60);
            for (label, alias, want_t_len) in [
                ("frame_t_l_minus_1", alias_m1.as_str(), FRAME_L - 1),
                ("frame_t_l", alias_l.as_str(), FRAME_L),
            ] {
                let msgs = exec_simple_ok(
                    &mut conn,
                    &format!("SELECT 1::int4 AS {alias}"),
                    &format!("{proto_label}/{label}"),
                );
                assert_eq!(
                    msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                    vec![b'T', b'D', b'C', b'Z']
                );
                assert_eq!(msgs[0].1.len(), want_t_len);
            }
            let frame_t_rej_q = simple_query_large(
                &mut conn,
                &format!("SELECT 1::int4 AS {alias_p1}"),
            );
            assert_eq!(
                frame_t_rej_q.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z']
            );
            assert_bound_error_frame(
                &frame_t_rej_q[0],
                "54000",
                "output frame exceeds maximum byte budget",
                &format!("{proto_label}/frame_t_l_plus_1_q"),
            );

            // Extended Describe Statement ('D'/'S') rejects oversized 'T' cleanly after 't'.
            send_parse(
                &mut conn,
                "s_desc25",
                &format!("SELECT 1::int4 AS {alias_p1}"),
                &[],
            );
            send_describe(&mut conn, b'S', "s_desc25");
            let desc_rej = sync_and_read(&mut conn);
            assert_eq!(
                desc_rej.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'1', b't', b'E', b'Z'],
                "pg_lifecycle_25 ({proto_label}/frame_t_desc_ext): {desc_rej:?}"
            );
            assert_bound_error_frame(
                &desc_rej[2],
                "54000",
                "output frame exceeds maximum byte budget",
                &format!("{proto_label}/frame_t_desc_ext"),
            );
            send_close(&mut conn, b'S', "s_desc25");
            assert_eq!(
                sync_and_read(&mut conn),
                vec![(b'3', vec![]), (b'Z', vec![b'I'])]
            );

            let snap_frame = service.result_materialization_snapshot();
            assert_eq!(snap_frame.peak_output_frame_bytes, FRAME_L);
            assert_eq!(snap_frame.total_rejected_output_field_budget, 0);
            assert_eq!(snap_frame.total_rejected_output_row_budget, 0);
            assert!(snap_frame.total_rejected_output_frame_budget >= 3);
            verified_subscenarios += 1;
        }

        // ---------------------------------------------------------------------
        // Section 7: Recoverable Pre-Frame Error in Explicit Transaction
        // (BEGIN -> uncommitted UPDATE -> 54000 -> Z('E') -> 25P02 -> ROLLBACK -> I)
        // ---------------------------------------------------------------------
        {
            let _guard = OutputBudgetGuard::install(
                &service,
                PgOutputBoundsBudget {
                    max_output_field_bytes: 32,
                    max_output_row_bytes: 64,
                    max_output_frame_bytes: 64,
                },
            );

            // 7a. Simple Query Q inside explicit transaction.
            let begin_q = exec_simple_ok(&mut conn, "BEGIN", &format!("{proto_label}/txn_q_begin"));
            assert_eq!(begin_q.last(), Some(&(b'Z', vec![b'T'])));
            let upd_q = exec_simple_ok(
                &mut conn,
                &format!("UPDATE public.{TABLE} SET v = 'uncommitted_25_q' WHERE id = 1"),
                &format!("{proto_label}/txn_q_update"),
            );
            assert_eq!(upd_q.last(), Some(&(b'Z', vec![b'T'])));
            assert_observers_s0(
                &mut observer_pg,
                &mut observer_mysql,
                &format!("{proto_label}/txn_q_before_error"),
            );

            let over_sql = format!("SELECT '{}'::text AS v", "w".repeat(33));
            let err_q = simple_query_large(&mut conn, &over_sql);
            assert_eq!(
                err_q.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "pg_lifecycle_25 ({proto_label}/txn_q_err): {err_q:?}"
            );
            assert_bound_error_frame(
                &err_q[0],
                "54000",
                "output field exceeds maximum byte budget",
                &format!("{proto_label}/txn_q_err"),
            );
            assert_eq!(err_q[1].1, vec![b'E']);

            let aborted_q = simple_query_large(&mut conn, &select_s0_pg);
            assert_eq!(aborted_q.iter().map(|m| m.0).collect::<Vec<_>>(), vec![b'E', b'Z']);
            assert_eq!(parse_error_fields(&aborted_q[0].1).1.as_deref(), Some("25P02"));
            assert_eq!(aborted_q[1].1, vec![b'E']);

            let rb_q = exec_simple_ok(&mut conn, "ROLLBACK", &format!("{proto_label}/txn_q_rb"));
            assert_eq!(rb_q.last(), Some(&(b'Z', vec![b'I'])));
            let post_q = exec_simple_ok(&mut conn, &select_s0_pg, &format!("{proto_label}/txn_q_recover"));
            let post_q_rows: Vec<Vec<Option<Vec<u8>>>> = post_q
                .iter()
                .filter(|m| m.0 == b'D')
                .map(|m| parse_data_row(&m.1))
                .collect();
            assert_eq!(post_q_rows, expected_s0);
            assert_observers_s0(
                &mut observer_pg,
                &mut observer_mysql,
                &format!("{proto_label}/txn_q_after_rb"),
            );

            // 7b. Extended Query inside explicit transaction (with skipped trailing command).
            let begin_ext = exec_simple_ok(&mut conn, "BEGIN", &format!("{proto_label}/txn_ext_begin"));
            assert_eq!(begin_ext.last(), Some(&(b'Z', vec![b'T'])));
            let upd_ext = exec_simple_ok(
                &mut conn,
                &format!("UPDATE public.{TABLE} SET v = 'uncommitted_25_ext' WHERE id = 1"),
                &format!("{proto_label}/txn_ext_update"),
            );
            assert_eq!(upd_ext.last(), Some(&(b'Z', vec![b'T'])));

            send_parse(&mut conn, "s_over_ext", "SELECT $1::text AS v", &[25]);
            send_bind(&mut conn, "", "s_over_ext", &[0], &[Some(b"012345678901234567890123456789012")], &[0]);
            send_execute(&mut conn, "", 0);
            // Trailing write in same pipeline must be skipped after the 54000 Execute error.
            send_parse(
                &mut conn,
                "s_skip_ext",
                &format!("INSERT INTO public.{TABLE} (id, v) VALUES (99, 'must_not_run')"),
                &[],
            );
            send_bind(&mut conn, "", "s_skip_ext", &[], &[], &[]);
            send_execute(&mut conn, "", 0);
            let ext_txn_err = sync_and_read(&mut conn);
            assert_eq!(
                ext_txn_err.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'1', b'2', b'E', b'Z'],
                "pg_lifecycle_25 ({proto_label}/txn_ext_err): {ext_txn_err:?}"
            );
            assert_bound_error_frame(
                &ext_txn_err[2],
                "54000",
                "output field exceeds maximum byte budget",
                &format!("{proto_label}/txn_ext_err"),
            );
            assert_eq!(ext_txn_err[3].1, vec![b'E']);

            let rb_ext = exec_simple_ok(&mut conn, "ROLLBACK", &format!("{proto_label}/txn_ext_rb"));
            assert_eq!(rb_ext.last(), Some(&(b'Z', vec![b'I'])));
            send_close(&mut conn, b'S', "s_over_ext");
            assert_eq!(
                sync_and_read(&mut conn),
                vec![(b'3', vec![]), (b'Z', vec![b'I'])]
            );
            assert_observers_s0(
                &mut observer_pg,
                &mut observer_mysql,
                &format!("{proto_label}/txn_ext_after_rb"),
            );
            verified_subscenarios += 1;
        }

        terminate(conn);
        wait_pg_converged(&service, 1, &format!("{proto_label}/after_bounds"));
    }

    // =========================================================================
    // Section 8: Half-Frame Write Failure -> Immediate Close WITHOUT Appending
    // ErrorResponse / FATAL / CommandComplete / ReadyForQuery (Simple Q & Extended)
    // =========================================================================
    for (mode_label, is_extended) in [("half_frame_simple_q", false), ("half_frame_extended", true)]
    {
        let mut conn = connect_db(pg_addr, PROTOCOL_VERSION, &db);
        let begin = exec_simple_ok(&mut conn, "BEGIN", &format!("{mode_label}/begin"));
        assert_eq!(begin.last(), Some(&(b'Z', vec![b'T'])));
        let upd = exec_simple_ok(
            &mut conn,
            &format!("UPDATE public.{TABLE} SET v = '{mode_label}_uncommitted' WHERE id = 1"),
            &format!("{mode_label}/update"),
        );
        assert_eq!(upd.last(), Some(&(b'Z', vec![b'T'])));
        assert_observers_s0(
            &mut observer_pg,
            &mut observer_mysql,
            &format!("{mode_label}/before_fault"),
        );

        // Use io::ErrorKind::Other intentionally: if mark_framing_broken() were
        // omitted, the worker's generic write_connection_failure fallback would
        // append a FATAL ErrorResponse onto the half-written 'D' frame!
        const PARTIAL_PREFIX: usize = 7;
        let _fault = install_output_write_fault(
            b'D',
            0,
            PgOutputWriteFaultMode::FailAfterPartialPrefix {
                prefix_bytes: PARTIAL_PREFIX,
                kind: io::ErrorKind::Other,
            },
        );

        if !is_extended {
            send(&mut conn, b'Q', &[select_s0_pg.as_bytes(), b"\0"].concat());
            // First complete frame ('T') arrives intact.
            let t_frame = read_large(&mut conn);
            assert_eq!(t_frame.0, b'T', "pg_lifecycle_25 ({mode_label}): expected complete T");
        } else {
            send_parse(&mut conn, "s_hf", &select_s0_pg, &[]);
            send_bind(&mut conn, "", "s_hf", &[], &[], &[]);
            send_execute(&mut conn, "", 0);
            send(&mut conn, b'S', b"");
            assert_eq!(read_large(&mut conn), (b'1', vec![]));
            assert_eq!(read_large(&mut conn), (b'2', vec![]));
        }

        // After the last complete frame, the server must send ONLY the exact
        // 7-byte partial 'D' prefix and then close cleanly (EOF) with NO E/FATAL/C/Z!
        let mut tail = Vec::new();
        conn.read_to_end(&mut tail).unwrap();
        assert_eq!(
            tail.len(),
            PARTIAL_PREFIX,
            "pg_lifecycle_25 ({mode_label}): expected exact {PARTIAL_PREFIX}-byte half-frame before EOF, got {} bytes: {tail:?}",
            tail.len()
        );
        assert_eq!(
            tail[0], b'D',
            "pg_lifecycle_25 ({mode_label}): partial frame must start with DataRow tag 'D'"
        );
        assert!(
            !tail.windows(5).any(|w| w == b"FATAL" || w == b"ERROR"),
            "pg_lifecycle_25 ({mode_label}): must not append FATAL/ERROR after half-frame"
        );
        drop(conn);

        wait_pg_converged(&service, 1, &format!("{mode_label}/after_close"));
        // Uncommitted transaction from the broken connection must be rolled back,
        // observed by PG observer B, MySQL observer M, and a brand-new PG connection A2.
        assert_observers_s0(
            &mut observer_pg,
            &mut observer_mysql,
            &format!("{mode_label}/after_rollback"),
        );
        let mut fresh_pg = connect_db(pg_addr, PROTOCOL_VERSION, &db);
        let fresh_msgs = exec_simple_ok(&mut fresh_pg, &select_s0_pg, &format!("{mode_label}/fresh_pg"));
        let fresh_rows: Vec<Vec<Option<Vec<u8>>>> = fresh_msgs
            .iter()
            .filter(|m| m.0 == b'D')
            .map(|m| parse_data_row(&m.1))
            .collect();
        assert_eq!(fresh_rows, expected_s0);
        terminate(fresh_pg);
        wait_pg_converged(&service, 1, &format!("{mode_label}/after_fresh_close"));
        verified_subscenarios += 1;
    }

    // =========================================================================
    // Section 9: Cleanup Fixtures Outside Transaction & Final Convergence
    // =========================================================================
    terminate(observer_pg);
    drop(observer_mysql);
    wait_pg_converged(&service, 0, "before_drop_table");
    {
        let mut cleaner = connect_db(pg_addr, PROTOCOL_VERSION, &db);
        let dropped = exec_simple_ok(
            &mut cleaner,
            &format!("DROP TABLE public.{TABLE}"),
            "drop_table",
        );
        assert_eq!(dropped.last(), Some(&(b'Z', vec![b'I'])));
        terminate(cleaner);
    }
    wait_pg_converged(&service, 0, "final_before_shutdown");
    assert!(
        verified_subscenarios >= 12,
        "pg_lifecycle_25: expected >= 12 verified subscenarios, got {verified_subscenarios}"
    );
}
