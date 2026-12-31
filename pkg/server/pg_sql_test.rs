// Copyright 2026 AsterSQL.

#[test]
fn postgres_create_table_mapping() {
    let sql = r#"CREATE TABLE public."CaseSensitiveTable" (
        "small" smallint,
        "regular" integer,
        "large" bigint,
        "single" real,
        "double" double precision,
        "amount" numeric(12, 3) DEFAULT 1.250,
        "ratio" decimal(8, 2),
        "enabled" boolean NOT NULL DEFAULT true,
        "fixed" char(4),
        "varying" varchar(24) DEFAULT 'integer bytea',
        "body" text,
        "payload" bytea,
        "day" date,
        "clock" time(3),
        "stamp" timestamp(3) DEFAULT CURRENT_TIMESTAMP(3)
    )"#;
    let adapted = crate::pg_sql::adapt(sql).unwrap();
    for expected in [
        "`small` SMALLINT",
        "`regular` INT",
        "`large` BIGINT",
        "`single` FLOAT",
        "`double` DOUBLE",
        "`amount` DECIMAL(12, 3)",
        "`ratio` DECIMAL(8, 2)",
        "`enabled` BOOLEAN",
        "`fixed` CHAR(4)",
        "`varying` VARCHAR(24) DEFAULT 'integer bytea'",
        "`body` TEXT",
        "`payload` BLOB",
        "`day` DATE",
        "`clock` TIME(3)",
        "`stamp` TIMESTAMP(3)",
    ] {
        assert!(adapted.contains(expected), "missing {expected}: {adapted}");
    }
    assert!(adapted.starts_with("CREATE TABLE public.`CaseSensitiveTable`"));
}

#[test]
fn postgres_create_table_rejects_unsupported_identity_types() {
    for ty in ["serial", "bigserial"] {
        let error =
            crate::pg_sql::adapt(&format!("CREATE TABLE public.t (id {ty})")).expect_err(ty);
        assert_eq!(error.0, "0A000");
    }
    assert_eq!(
        crate::pg_sql::adapt("CREATE TABLE public.t (id integer")
            .unwrap_err()
            .0,
        "42601"
    );
    assert_eq!(
        crate::pg_sql::adapt("CREATE TABLE public.t (id integer /* open)")
            .unwrap_err()
            .0,
        "42601"
    );
}

#[test]
fn postgres_create_table_preserves_literals_and_comments() {
    let sql = "CREATE TABLE public.t (note varchar(20) DEFAULT 'serial bytea', /* integer */ payload bytea)";
    let adapted = crate::pg_sql::adapt(sql).unwrap();
    assert!(adapted.contains("DEFAULT 'serial bytea'"));
    assert!(adapted.contains("/* integer */"));
    assert!(adapted.contains("payload BLOB"));
}

#[test]
fn postgres_alter_column_mapping() {
    let cases = [
        (
            "ALTER TABLE test.t ADD COLUMN amount numeric(12, 3) DEFAULT 1.25",
            "ALTER TABLE test.t ADD COLUMN amount DECIMAL(12, 3) DEFAULT 1.25",
        ),
        (
            "ALTER TABLE test.t RENAME COLUMN amount TO total",
            "ALTER TABLE test.t RENAME COLUMN amount TO total",
        ),
        (
            "ALTER TABLE test.t ALTER COLUMN total TYPE varchar(40)",
            "ALTER TABLE test.t MODIFY COLUMN total VARCHAR(40)",
        ),
        (
            "ALTER TABLE test.t ALTER COLUMN total SET DEFAULT 'ready'",
            "ALTER TABLE test.t ALTER COLUMN total SET DEFAULT 'ready'",
        ),
        (
            "ALTER TABLE test.t ALTER COLUMN total DROP DEFAULT",
            "ALTER TABLE test.t ALTER COLUMN total DROP DEFAULT",
        ),
        (
            "ALTER TABLE test.t DROP COLUMN IF EXISTS total",
            "ALTER TABLE test.t DROP COLUMN IF EXISTS total",
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(crate::pg_sql::adapt(sql).unwrap(), expected, "{sql}");
    }

    for sql in [
        "ALTER TABLE test.t ALTER COLUMN total TYPE bigint USING total::bigint",
        "ALTER TABLE test.t DROP COLUMN total CASCADE",
        "ALTER TABLE test.t ADD COLUMN a integer, ADD COLUMN b integer",
    ] {
        assert_eq!(crate::pg_sql::adapt(sql).unwrap_err().0, "0A000", "{sql}");
    }
}

#[test]
fn pg_scalar_20_float_column_aliases() {
    assert_eq!(
        crate::pg_sql::adapt("CREATE TABLE t (f FLOAT4, d FLOAT8)").unwrap(),
        "CREATE TABLE t (f FLOAT, d DOUBLE)"
    );
}

#[test]
fn pg09_12_values_source() {
    let sql = "SELECT rank() OVER(ORDER BY x) FROM (VALUES ($1),(NULL::int4)) t(x)";
    let (source, offsets) = crate::pg_sql::values_parameter_source(sql).unwrap();
    assert_eq!(
        source,
        "SELECT rank() OVER(ORDER BY x) FROM (VALUES ROW ($1),ROW (NULL::int4)) t(x)"
    );
    assert_eq!(
        offsets,
        vec![sql.find("($1").unwrap(), sql.find("(NULL").unwrap()]
    );
    assert_eq!(crate::pg_sql::adapt(sql).unwrap(), source);
    assert_eq!(
        crate::pg_sql::adapt("SELECT x FROM (VALUES(1),(2)) t(x)").unwrap(),
        "SELECT x FROM (VALUES ROW(1),ROW (2)) t(x)"
    );
    for sql in [
        "INSERT INTO t VALUES ($1),($2)",
        "SELECT 'VALUES ($1),($2)' AS s",
    ] {
        assert_eq!(
            crate::pg_sql::values_parameter_source(sql).unwrap(),
            (sql.to_owned(), vec![])
        );
    }
}

#[test]
fn pg10_28_old_new_capability_gate_is_lexical_and_syntax_checked() {
    for sql in [
        "UPDATE t SET v=99 RETURNING WITH (OLD AS o, NEW AS n) o.v,n.v",
        "DELETE FROM t RETURNING /* comment */ WITH (OLD AS \"before\") \"before\".*",
        "INSERT INTO t VALUES(1) RETURNING WITH (NEW AS n) n.*",
    ] {
        assert_eq!(
            crate::pg_sql::check_returning_aliases(sql).unwrap_err().0,
            "0A000"
        );
        assert_eq!(
            crate::pg_result::prepare_command(sql).err().unwrap().0,
            "0A000"
        );
    }
    for sql in [
        "SELECT 'RETURNING WITH (OLD AS o) o.v'",
        "UPDATE t SET v=99 RETURNING WITH (OLD o) o.v",
        "UPDATE t SET v=99 RETURNING WITH (OLD AS o, OLD AS p) o.v",
        "UPDATE t SET v=99 RETURNING WITH (OLD AS o)",
        "UPDATE t SET RETURNING WITH (OLD AS o) o.v",
    ] {
        assert!(crate::pg_sql::check_returning_aliases(sql).is_ok(), "{sql}");
    }
}

#[test]
fn query_statement_text_preserves_quoted_semicolons() {
    for source in [
        "SELECT ';' AS marker",
        "; /* ; comment */ SELECT ';' AS marker;;",
        "-- ; comment\n ; SELECT ';' AS marker; -- trailing ;",
    ] {
        assert_eq!(
            crate::pg_sql::query_statement_text(source).unwrap(),
            "SELECT ';' AS marker"
        );
    }
    assert_eq!(
        crate::pg_sql::query_statement_text("; /* ; */ ;").unwrap(),
        ""
    );
}

#[test]
fn pg13_011_user_type_creation_gate() {
    for sql in [
        "CREATE DOMAIN public.positive AS integer CHECK (VALUE>0)",
        "/* before */ CREATE /* kind */ DOMAIN public.d AS integer",
        "CREATE TYPE public.pair AS (id integer, label text)",
        "CREATE TYPE public.mood AS ENUM ('good','bad')",
    ] {
        assert_eq!(crate::pg_sql::adapt(sql).unwrap_err().0, "0A000", "{sql}");
    }
    for sql in [
        "CREATE TABLE public.type(id integer)",
        "SELECT 'CREATE TYPE'",
        "SELECT 1 AS domain",
    ] {
        assert!(crate::pg_sql::adapt(sql).is_ok(), "{sql}");
    }
}

#[test]
fn pg13_023_default_literal_escapes() {
    assert_eq!(
        super::pg_sql::adapt("CREATE TABLE t (v text DEFAULT 'a\\b')").unwrap(),
        "CREATE TABLE t (v TEXT DEFAULT 'a\\\\b')"
    );
    assert_eq!(
        super::pg_sql::adapt("CREATE TABLE t (v text DEFAULT E'a\\\\b')").unwrap(),
        "CREATE TABLE t (v TEXT DEFAULT 'a\\\\b')"
    );
}

#[test]
fn pg13_034_interval_ddl_adaptation() {
    for declaration in [
        "interval",
        "interval(3)",
        "interval day to second(2)",
        "interval year to month",
    ] {
        let sql = format!("CREATE TABLE t(v {declaration})");
        let adapted = crate::pg_sql::adapt(&sql).unwrap();
        assert!(
            adapted.contains(&declaration.replacen("interval", "INTERVAL", 1)),
            "{adapted}"
        );
    }
}

#[test]
fn pg_copy_01() {
    use crate::pg_conn::PgService;
    use crate::pg_copy::{
        CopyColumnSelection, CopyDirective, CopyDirection, CopyFormat, CopyHeader,
        CopyLogVerbosity, CopyOnError, CopyQueryKind, CopySource, CopyTarget,
        reject_copy_execution, validate_copy_rejection_boundaries,
    };
    use crate::runtime::{BootstrapAuthMode, CanonicalConnectionDomain, ConcreteSessionDriver};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn read_msg(socket: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut header = [0u8; 5];
        socket.read_exact(&mut header).unwrap();
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        assert!(
            (4..1 << 20).contains(&len),
            "unexpected wire message length {len}"
        );
        let mut body = vec![0u8; len - 4];
        socket.read_exact(&mut body).unwrap();
        (header[0], body)
    }

    fn send_msg(socket: &mut TcpStream, tag: u8, body: &[u8]) {
        socket.write_all(&[tag]).unwrap();
        socket
            .write_all(&((body.len() + 4) as u32).to_be_bytes())
            .unwrap();
        socket.write_all(body).unwrap();
        socket.flush().unwrap();
    }

    fn error_field(body: &[u8], tag: u8) -> Option<&str> {
        body.split(|byte| *byte == 0)
            .find(|field| field.first() == Some(&tag))
            .and_then(|field| std::str::from_utf8(&field[1..]).ok())
    }

    fn read_until_ready_forbid_copy_start(
        socket: &mut TcpStream,
        context: &str,
    ) -> Vec<(u8, Vec<u8>)> {
        let mut messages = Vec::new();
        loop {
            let msg = read_msg(socket);
            assert!(
                !matches!(msg.0, b'G' | b'H' | b'W'),
                "{context}: must not send CopyInResponse(G)/CopyOutResponse(H)/CopyBothResponse(W), got {:?}",
                msg.0 as char
            );
            let done = msg.0 == b'Z';
            messages.push(msg);
            if done {
                return messages;
            }
        }
    }

    fn simple_query_checked(
        socket: &mut TcpStream,
        sql: &str,
        context: &str,
    ) -> Vec<(u8, Vec<u8>)> {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        send_msg(socket, b'Q', &body);
        read_until_ready_forbid_copy_start(socket, context)
    }

    fn extended_copy_attempt(
        socket: &mut TcpStream,
        sql: &str,
        context: &str,
    ) -> Vec<(u8, Vec<u8>)> {
        let mut parse = Vec::new();
        parse.push(0); // unnamed statement
        parse.extend_from_slice(sql.as_bytes());
        parse.push(0);
        parse.extend_from_slice(&0i16.to_be_bytes());
        send_msg(socket, b'P', &parse);

        let mut bind = Vec::new();
        bind.push(0); // unnamed portal
        bind.push(0); // unnamed statement
        bind.extend_from_slice(&0i16.to_be_bytes()); // param format count
        bind.extend_from_slice(&0i16.to_be_bytes()); // param value count
        bind.extend_from_slice(&0i16.to_be_bytes()); // result format count
        send_msg(socket, b'B', &bind);

        let mut execute = Vec::new();
        execute.push(0); // unnamed portal
        execute.extend_from_slice(&0u32.to_be_bytes()); // max_rows = 0
        send_msg(socket, b'E', &execute);

        send_msg(socket, b'S', b"");
        read_until_ready_forbid_copy_start(socket, context)
    }

    fn connect_pg(addr: SocketAddr, version: u32, extra_params: &[(&str, &str)]) -> TcpStream {
        let mut socket = TcpStream::connect(addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut body = version.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0root\0client_encoding\0UTF8\0");
        for (name, value) in extra_params {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        socket
            .write_all(&((body.len() + 4) as u32).to_be_bytes())
            .unwrap();
        socket.write_all(&body).unwrap();
        socket.flush().unwrap();
        socket
    }

    fn connect_ready(addr: SocketAddr, version: u32) -> TcpStream {
        let mut socket = connect_pg(addr, version, &[]);
        let auth = read_msg(&mut socket);
        assert_eq!(auth, (b'R', 0u32.to_be_bytes().to_vec()));
        let messages = read_until_ready_forbid_copy_start(&mut socket, "startup");
        assert_eq!(messages.last(), Some(&(b'Z', b"I".to_vec())));
        socket
    }

    // =========================================================================
    // Scenario 1: AST parsing — FROM STDIN, Table/SELECT TO STDOUT, column list,
    // quoted identifiers, source spans, FORMAT variants, and non-COPY passthrough.
    // =========================================================================
    {
        let sql = r#"/* lead */ COPY public."CaseTable" ("Id", v, "quoted""col") FROM STDIN WITH (FORMAT text, DELIMITER E'\t', NULL '\N', ENCODING 'UTF8')"#;
        let directive = crate::pg_sql::parse_copy_directive(sql)
            .expect("valid STDIN COPY must parse")
            .expect("COPY must return Some");
        let CopyDirective::Copy(stmt) = &directive else {
            panic!("expected CopyDirective::Copy");
        };
        assert_eq!(stmt.direction, CopyDirection::From);
        assert_eq!(
            &sql[stmt.direction_span.start..stmt.direction_span.end],
            "FROM"
        );
        assert!(matches!(stmt.target, CopyTarget::Stdin(span) if &sql[span.start..span.end] == "STDIN"));
        match &stmt.source {
            CopySource::Table { relation, columns } => {
                let schema = relation.schema.as_ref().expect("schema must be present");
                assert_eq!(schema.value, "public");
                assert!(!schema.quoted);
                assert_eq!(&sql[schema.span.start..schema.span.end], "public");
                assert_eq!(relation.table.value, "CaseTable");
                assert!(relation.table.quoted);
                assert_eq!(
                    &sql[relation.table.span.start..relation.table.span.end],
                    "\"CaseTable\""
                );
                let columns = columns.as_ref().expect("column list must be present");
                assert_eq!(columns.columns.len(), 3);
                assert_eq!(columns.columns[0].value, "Id");
                assert!(columns.columns[0].quoted);
                assert_eq!(
                    &sql[columns.columns[0].span.start..columns.columns[0].span.end],
                    "\"Id\""
                );
                assert_eq!(columns.columns[1].value, "v");
                assert!(!columns.columns[1].quoted);
                assert_eq!(columns.columns[2].value, "quoted\"col");
                assert!(columns.columns[2].quoted);
                assert_eq!(
                    &sql[columns.columns[2].span.start..columns.columns[2].span.end],
                    "\"quoted\"\"col\""
                );
            }
            other => panic!("expected CopySource::Table, got {other:?}"),
        }
        assert_eq!(stmt.options.effective_format(), CopyFormat::Text);
        assert_eq!(stmt.options.effective_delimiter(), b'\t');
        assert_eq!(stmt.options.effective_null(), "\\N");
        let fmt_opt = stmt.options.format.as_ref().unwrap();
        assert_eq!(&sql[fmt_opt.name_span.start..fmt_opt.name_span.end], "FORMAT");
        assert_eq!(&sql[fmt_opt.value_span.start..fmt_opt.value_span.end], "text");
        assert_eq!(&sql[fmt_opt.span.start..fmt_opt.span.end], "FORMAT text");
        assert!(validate_copy_rejection_boundaries(&directive).is_ok());
        assert_eq!(reject_copy_execution(&directive).unwrap_err().state, "0A000");

        // Table TO STDOUT with CSV + quoted FORCE_QUOTE identifiers & spans
        let csv_sql = r#"COPY "MySchema"."Items" (b, a) TO STDOUT (FORMAT csv, HEADER true, DELIMITER '|', QUOTE '''', ESCAPE '\', FORCE_QUOTE ("b", a))"#;
        let directive = crate::pg_sql::parse_copy_directive(csv_sql)
            .expect("valid CSV STDOUT COPY must parse")
            .expect("COPY must return Some");
        let CopyDirective::Copy(stmt) = &directive else {
            panic!("expected CopyDirective::Copy");
        };
        assert_eq!(stmt.direction, CopyDirection::To);
        assert!(matches!(stmt.target, CopyTarget::Stdout(_)));
        assert_eq!(stmt.options.effective_format(), CopyFormat::Csv);
        assert_eq!(stmt.options.effective_header(), CopyHeader::On);
        assert_eq!(stmt.options.effective_delimiter(), b'|');
        assert_eq!(stmt.options.effective_quote(), b'\'');
        assert_eq!(stmt.options.effective_escape(), b'\\');
        match &stmt.options.force_quote.as_ref().unwrap().value {
            CopyColumnSelection::Columns { columns, .. } => {
                assert_eq!(columns.len(), 2);
                assert_eq!(columns[0].value, "b");
                assert!(columns[0].quoted);
                assert_eq!(
                    &csv_sql[columns[0].span.start..columns[0].span.end],
                    "\"b\""
                );
                assert_eq!(columns[1].value, "a");
                assert!(!columns[1].quoted);
            }
            other => panic!("expected column list in FORCE_QUOTE, got {other:?}"),
        }
        assert!(validate_copy_rejection_boundaries(&directive).is_ok());

        // SELECT TO STDOUT with CSV + FORCE_QUOTE * + preserved inner query span
        let query_sql = r#"COPY (SELECT id, "Label" FROM public.items WHERE id > 1 ORDER BY id) TO STDOUT WITH (FORMAT csv, HEADER, FORCE_QUOTE *)"#;
        let directive = crate::pg_sql::parse_copy_directive(query_sql)
            .expect("valid SELECT TO STDOUT COPY must parse")
            .expect("COPY must return Some");
        let CopyDirective::Copy(stmt) = &directive else {
            panic!("expected CopyDirective::Copy");
        };
        match &stmt.source {
            CopySource::Query {
                sql: inner,
                query_span,
                kind,
                ..
            } => {
                assert_eq!(*kind, CopyQueryKind::Select);
                assert_eq!(
                    inner,
                    r#"SELECT id, "Label" FROM public.items WHERE id > 1 ORDER BY id"#
                );
                assert_eq!(&query_sql[query_span.start..query_span.end], inner);
            }
            other => panic!("expected CopySource::Query, got {other:?}"),
        }
        assert!(matches!(
            stmt.options.force_quote.as_ref().unwrap().value,
            CopyColumnSelection::All(_)
        ));
        assert!(validate_copy_rejection_boundaries(&directive).is_ok());

        // VALUES query TO STDOUT + BINARY modern/legacy + table literally named `binary`
        for (sql, expected_fmt) in [
            ("COPY (VALUES (1, 'a'), (2, 'b')) TO STDOUT", CopyFormat::Text),
            (
                "COPY public.items TO STDOUT WITH (FORMAT binary)",
                CopyFormat::Binary,
            ),
            ("COPY BINARY public.items FROM STDIN", CopyFormat::Binary),
            ("COPY binary (id) FROM STDIN", CopyFormat::Text),
            (
                "COPY public.items FROM STDIN WITH (ON_ERROR stop)",
                CopyFormat::Text,
            ),
            (
                "COPY public.items (a, \"A\") FROM STDIN",
                CopyFormat::Text,
            ),
        ] {
            let directive = crate::pg_sql::parse_copy_directive(sql)
                .unwrap_or_else(|e| panic!("failed to parse {sql}: {e:?}"))
                .unwrap_or_else(|| panic!("expected Some for {sql}"));
            let CopyDirective::Copy(stmt) = &directive else {
                panic!("expected Copy for {sql}");
            };
            assert_eq!(stmt.options.effective_format(), expected_fmt, "{sql}");
            assert!(validate_copy_rejection_boundaries(&directive).is_ok(), "{sql}");
        }

        // Non-COPY ordinary SQL must return Ok(None) untouched
        for non_copy in [
            "",
            "   ;  ",
            "SELECT 1",
            "CREATE TABLE copy (id integer)",
            "SELECT 'COPY t FROM STDIN'",
            "/* comment */ SELECT 1",
            "\"copy\" FROM STDIN",
        ] {
            assert_eq!(
                crate::pg_sql::parse_copy_directive(non_copy),
                Ok(None),
                "non-COPY SQL must return None: {non_copy}"
            );
        }
    }

    // =========================================================================
    // Scenario 2: Duplicate, illegal, malformed, and wrong-direction options.
    // =========================================================================
    {
        let invalid_cases = [
            // Duplicate options
            ("duplicate_format", "COPY t FROM STDIN WITH (FORMAT text, FORMAT csv)", "42601"),
            ("duplicate_delimiter", "COPY t FROM STDIN WITH (DELIMITER ',', DELIMITER '|')", "42601"),
            ("duplicate_header", "COPY t FROM STDIN WITH (HEADER true, HEADER false)", "42601"),
            ("duplicate_binary_legacy", "COPY BINARY t FROM STDIN WITH (FORMAT binary)", "42601"),
            ("duplicate_using_delimiters", "COPY t FROM STDIN USING DELIMITERS ',' WITH (DELIMITER '|')", "42601"),
            ("duplicate_encoding", "COPY t FROM STDIN WITH (ENCODING 'UTF8', ENCODING 'UTF8')", "42601"),
            // Duplicate column name (case-folded)
            ("duplicate_column", "COPY t (a, A) FROM STDIN", "42701"),
            // Illegal / unrecognized option names & malformed syntax
            ("unknown_option", "COPY t FROM STDIN WITH (BOGUS true)", "42601"),
            ("quoted_upper_option", "COPY t FROM STDIN WITH (\"FORMAT\" text)", "42601"),
            ("removed_oids_option", "COPY t FROM STDIN WITH (OIDS true)", "42601"),
            ("empty_option_list", "COPY t FROM STDIN WITH ()", "42601"),
            ("empty_column_list", "COPY t () FROM STDIN", "42601"),
            ("missing_format_arg", "COPY t FROM STDIN WITH (FORMAT)", "42601"),
            ("unrecognized_format", "COPY t FROM STDIN WITH (FORMAT xml)", "22023"),
            ("uppercase_format_string", "COPY t FROM STDIN WITH (FORMAT 'CSV')", "22023"),
            ("invalid_header_value", "COPY t FROM STDIN WITH (FORMAT csv, HEADER bogus)", "22023"),
            ("invalid_on_error", "COPY t FROM STDIN WITH (ON_ERROR skip)", "22023"),
            ("invalid_log_verbosity", "COPY t FROM STDIN WITH (LOG_VERBOSITY loud)", "22023"),
            ("reject_limit_zero", "COPY t FROM STDIN WITH (ON_ERROR ignore, REJECT_LIMIT 0)", "22023"),
            ("reject_limit_negative", "COPY t FROM STDIN WITH (ON_ERROR ignore, REJECT_LIMIT -5)", "22023"),
            ("reject_limit_without_ignore", "COPY t FROM STDIN WITH (ON_ERROR stop, REJECT_LIMIT 5)", "22023"),
            ("unsupported_encoding", "COPY t FROM STDIN WITH (ENCODING 'LATIN1')", "0A000"),
            ("invalid_encoding", "COPY t FROM STDIN WITH (ENCODING 'NO_SUCH_ENC')", "22023"),
            ("multibyte_delimiter", "COPY t FROM STDIN WITH (DELIMITER 'ab')", "0A000"),
            ("standard_backslash_t_delimiter", "COPY t FROM STDIN WITH (DELIMITER '\\t')", "0A000"),
            ("newline_delimiter", "COPY t FROM STDIN WITH (DELIMITER E'\\n')", "0A000"),
            ("same_delimiter_and_quote", "COPY t FROM STDIN WITH (FORMAT csv, DELIMITER ',', QUOTE ',')", "0A000"),
            ("null_contains_delimiter", "COPY t FROM STDIN WITH (FORMAT csv, NULL 'a,b')", "0A000"),
            ("binary_with_delimiter", "COPY t FROM STDIN WITH (FORMAT binary, DELIMITER ',')", "0A000"),
            ("binary_with_header", "COPY t FROM STDIN WITH (FORMAT binary, HEADER true)", "0A000"),
            ("binary_with_null", "COPY t FROM STDIN WITH (FORMAT binary, NULL '')", "0A000"),
            ("text_with_quote", "COPY t FROM STDIN WITH (FORMAT text, QUOTE '\"')", "0A000"),
            ("text_with_escape", "COPY t FROM STDIN WITH (FORMAT text, ESCAPE '\\')", "0A000"),
            ("text_with_force_quote", "COPY t TO STDOUT WITH (FORMAT text, FORCE_QUOTE *)", "0A000"),
            ("copy_query_parameter", "COPY (SELECT $1) TO STDOUT", "42P02"),
            ("multi_statement_copy", "COPY t FROM STDIN; SELECT 1", "42601"),
            ("only_not_allowed", "COPY ONLY t FROM STDIN", "42601"),
            ("query_with_column_list", "COPY (SELECT 1) (a) TO STDOUT", "42601"),
            ("dml_without_returning", "COPY (INSERT INTO t VALUES (1)) TO STDOUT", "0A000"),
            // Wrong-direction target / query / options
            ("from_stdout", "COPY t FROM STDOUT", "42601"),
            ("to_stdin", "COPY t TO STDIN", "42601"),
            ("query_from_stdin", "COPY (SELECT 1) FROM STDIN", "42601"),
            ("force_quote_on_from", "COPY t FROM STDIN WITH (FORMAT csv, FORCE_QUOTE *)", "0A000"),
            ("force_not_null_on_to", "COPY t TO STDOUT WITH (FORMAT csv, FORCE_NOT_NULL (a))", "0A000"),
            ("force_null_on_to", "COPY t TO STDOUT WITH (FORMAT csv, FORCE_NULL (a))", "0A000"),
            ("default_on_to", "COPY t TO STDOUT WITH (DEFAULT 'x')", "0A000"),
            ("header_match_on_to", "COPY t TO STDOUT WITH (FORMAT csv, HEADER match)", "0A000"),
            ("on_error_on_to", "COPY t TO STDOUT WITH (ON_ERROR stop)", "0A000"),
            ("reject_limit_on_to", "COPY t TO STDOUT WITH (REJECT_LIMIT 1)", "0A000"),
            ("log_verbosity_on_to", "COPY t TO STDOUT WITH (LOG_VERBOSITY default)", "0A000"),
            ("where_on_to", "COPY t TO STDOUT WHERE id > 1", "0A000"),
        ];
        for (name, sql, expected_state) in invalid_cases {
            let err = crate::pg_sql::parse_copy_directive(sql)
                .expect_err(&format!("{name} must fail parsing/validation: {sql}"));
            assert_eq!(
                err.state, expected_state,
                "{name}: unexpected SQLSTATE for `{sql}` (message: {})",
                err.message
            );
            assert!(
                err.pg_position(sql).is_some(),
                "{name}: missing error source position for `{sql}`"
            );
            // `pg_sql::adapt` must also enforce the same error state.
            let adapt_err = crate::pg_sql::adapt(sql)
                .expect_err(&format!("{name}: pg_sql::adapt must reject `{sql}`"));
            assert_eq!(adapt_err.0, expected_state, "{name}: adapt SQLSTATE mismatch");
        }
    }

    // =========================================================================
    // Scenario 3: Pre-execution rejection boundaries (server file, PROGRAM,
    // START_REPLICATION, DML RETURNING, and advanced un-opened options).
    // =========================================================================
    {
        let boundary_cases = [
            ("server_file_from", "COPY public.t FROM '/nonexistent/in.csv'"),
            ("server_file_to", "COPY public.t TO '/nonexistent/out.csv'"),
            ("server_file_query_to", "COPY (SELECT 1) TO '/nonexistent/out.csv'"),
            ("program_from", "COPY public.t FROM PROGRAM 'echo 1'"),
            ("program_to", "COPY public.t TO PROGRAM 'cat'"),
            ("program_query_to", "COPY (SELECT 1) TO PROGRAM 'cat'"),
            ("start_replication_logical", "START_REPLICATION SLOT s LOGICAL 0/0"),
            ("start_replication_physical", "START_REPLICATION 0/0"),
            ("option_freeze", "COPY public.t FROM STDIN WITH (FREEZE true)"),
            ("option_where", "COPY public.t FROM STDIN WHERE id > 0"),
            ("option_default", "COPY public.t FROM STDIN WITH (DEFAULT '\\D')"),
            ("option_on_error_ignore", "COPY public.t FROM STDIN WITH (ON_ERROR ignore)"),
            (
                "option_on_error_reject_limit",
                "COPY public.t FROM STDIN WITH (ON_ERROR ignore, REJECT_LIMIT 10)",
            ),
            ("option_log_verbosity", "COPY public.t FROM STDIN WITH (LOG_VERBOSITY verbose)"),
            (
                "option_force_not_null",
                "COPY public.t FROM STDIN WITH (FORMAT csv, FORCE_NOT_NULL (v))",
            ),
            (
                "option_force_null",
                "COPY public.t FROM STDIN WITH (FORMAT csv, FORCE_NULL (v))",
            ),
            (
                "query_insert_returning",
                "COPY (INSERT INTO public.t VALUES (1) RETURNING id) TO STDOUT",
            ),
            (
                "query_update_returning",
                "COPY (UPDATE public.t SET v = 'x' RETURNING id) TO STDOUT",
            ),
            (
                "query_delete_returning",
                "COPY (DELETE FROM public.t RETURNING id) TO STDOUT",
            ),
        ];
        for (name, sql) in boundary_cases {
            let directive = crate::pg_sql::parse_copy_directive(sql)
                .unwrap_or_else(|e| panic!("{name}: expected AST parse success for `{sql}`, got {e:?}"))
                .unwrap_or_else(|| panic!("{name}: expected Some directive for `{sql}`"));
            match name {
                "server_file_from" | "server_file_to" | "server_file_query_to" => {
                    assert!(matches!(
                        &directive,
                        CopyDirective::Copy(stmt) if matches!(stmt.target, CopyTarget::File(_))
                    ));
                }
                "program_from" | "program_to" | "program_query_to" => {
                    assert!(matches!(
                        &directive,
                        CopyDirective::Copy(stmt) if matches!(stmt.target, CopyTarget::Program(_))
                    ));
                }
                "start_replication_logical" | "start_replication_physical" => {
                    assert!(matches!(directive, CopyDirective::StartReplication { .. }));
                }
                "option_log_verbosity" => {
                    assert!(matches!(
                        &directive,
                        CopyDirective::Copy(stmt)
                            if stmt.options.log_verbosity.as_ref().map(|e| e.value)
                                == Some(CopyLogVerbosity::Verbose)
                    ));
                }
                "option_on_error_ignore" | "option_on_error_reject_limit" => {
                    assert!(matches!(
                        &directive,
                        CopyDirective::Copy(stmt)
                            if stmt.options.on_error.as_ref().map(|e| e.value)
                                == Some(CopyOnError::Ignore)
                    ));
                }
                "query_insert_returning" | "query_update_returning" | "query_delete_returning" => {
                    assert!(matches!(
                        &directive,
                        CopyDirective::Copy(stmt)
                            if matches!(
                                stmt.source,
                                CopySource::Query {
                                    kind: CopyQueryKind::DmlReturning,
                                    ..
                                }
                            )
                    ));
                }
                _ => {}
            }
            let err = validate_copy_rejection_boundaries(&directive)
                .expect_err(&format!("{name}: must be rejected at capability gate"));
            assert_eq!(err.state, "0A000", "{name}: expected 0A000, got {err:?}");
            assert!(
                err.pg_position(sql).is_some(),
                "{name}: rejection must carry source position"
            );
        }
    }

    // =========================================================================
    // Scenario 4: Real TCP PgService (protocol 3.0 & 3.2), Simple Q & Extended
    // P/B/E/S, zero filesystem/process side effects, no G/H/W frames, I/T/E
    // transaction recovery, and clean resource teardown.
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

    // Setup fixture table via real connection A (protocol 3.2) and observer B.
    let mut conn_a = connect_ready(addr, 196610);
    let mut conn_b = connect_ready(addr, 196610);
    let create = simple_query_checked(
        &mut conn_a,
        "CREATE TABLE public.pg_copy_01_probe (id integer, v text)",
        "setup_create",
    );
    assert_eq!(create[0].0, b'C');
    let seed = simple_query_checked(
        &mut conn_a,
        "INSERT INTO public.pg_copy_01_probe VALUES (1, 'seed')",
        "setup_seed",
    );
    assert_eq!(seed[0].0, b'C');

    let nonce = format!(
        "{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let file_probe = std::env::temp_dir().join(format!("astersql_pg_copy_01_file_{nonce}.csv"));
    let prog_probe = std::env::temp_dir().join(format!("astersql_pg_copy_01_prog_{nonce}.flag"));
    let file_probe_str = file_probe.to_string_lossy().replace('\'', "''");
    let prog_probe_str = prog_probe.to_string_lossy().replace('\'', "''");

    let wire_rejections: Vec<(&str, String, &str)> = vec![
        (
            "file_to",
            format!("COPY public.pg_copy_01_probe TO '{file_probe_str}'"),
            "0A000",
        ),
        (
            "file_from",
            format!("COPY public.pg_copy_01_probe FROM '{file_probe_str}'"),
            "0A000",
        ),
        (
            "program_to",
            format!("COPY public.pg_copy_01_probe TO PROGRAM 'touch {prog_probe_str}'"),
            "0A000",
        ),
        (
            "program_from",
            format!("COPY public.pg_copy_01_probe FROM PROGRAM 'touch {prog_probe_str}'"),
            "0A000",
        ),
        (
            "start_replication",
            "START_REPLICATION SLOT s LOGICAL 0/0".to_owned(),
            "0A000",
        ),
        (
            "stdin_unopened_text_header_gate",
            "COPY public.pg_copy_01_probe (id, v) FROM STDIN WITH (FORMAT text, HEADER true)"
                .to_owned(),
            "0A000",
        ),
        (
            "stdout_query_phase1_gate",
            "COPY (SELECT id, v FROM public.pg_copy_01_probe ORDER BY id) TO STDOUT WITH (FORMAT csv)"
                .to_owned(),
            "0A000",
        ),
        (
            "duplicate_option_wire",
            "COPY public.pg_copy_01_probe FROM STDIN WITH (FORMAT text, FORMAT csv)".to_owned(),
            "42601",
        ),
        (
            "wrong_direction_wire",
            "COPY public.pg_copy_01_probe FROM STDIN WITH (FORMAT csv, FORCE_QUOTE *)".to_owned(),
            "0A000",
        ),
        (
            "advanced_freeze_wire",
            "COPY public.pg_copy_01_probe FROM STDIN WITH (FREEZE true)".to_owned(),
            "0A000",
        ),
        (
            "advanced_where_wire",
            "COPY public.pg_copy_01_probe FROM STDIN WHERE id > 0".to_owned(),
            "0A000",
        ),
        (
            "advanced_on_error_ignore_wire",
            "COPY public.pg_copy_01_probe FROM STDIN WITH (ON_ERROR ignore, REJECT_LIMIT 2)"
                .to_owned(),
            "0A000",
        ),
    ];
    let multi_stmt_program_sql =
        format!("SELECT 1; COPY public.pg_copy_01_probe FROM PROGRAM 'touch {prog_probe_str}'");

    // Verify across both PG protocol 3.0 (196608) and 3.2 (196610).
    for (label, version) in [("proto_3_0", 196608u32), ("proto_3_2", 196610u32)] {
        // Startup replication parameter must reject with FATAL 0A000 and no W/G/H.
        for repl_val in ["true", "database"] {
            let mut repl_sock = connect_pg(addr, version, &[("replication", repl_val)]);
            let err = read_msg(&mut repl_sock);
            assert_eq!(
                err.0, b'E',
                "{label}/replication={repl_val}: expected FATAL ErrorResponse"
            );
            assert_eq!(error_field(&err.1, b'S'), Some("FATAL"));
            assert_eq!(error_field(&err.1, b'C'), Some("0A000"));
            let mut eof = [0u8; 1];
            assert_eq!(
                repl_sock.read(&mut eof).unwrap(),
                0,
                "{label}/replication={repl_val}: connection must close after FATAL"
            );
        }

        let mut sock = connect_ready(addr, version);

        for (case_name, sql, expected_state) in &wire_rejections {
            // Simple Query Q path
            let q_ctx = format!("{label}/Q/{case_name}");
            let q_msgs = simple_query_checked(&mut sock, sql, &q_ctx);
            assert_eq!(
                q_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{q_ctx}: expected [E, Z], got {:?}",
                q_msgs.iter().map(|m| m.0 as char).collect::<Vec<_>>()
            );
            assert_eq!(
                error_field(&q_msgs[0].1, b'C'),
                Some(*expected_state),
                "{q_ctx}: SQLSTATE mismatch, body={:?}",
                String::from_utf8_lossy(&q_msgs[0].1)
            );
            assert_eq!(q_msgs[1].1, b"I", "{q_ctx}: ReadyForQuery must remain I");

            // Extended Query P/B/E/S path
            let ext_ctx = format!("{label}/Ext/{case_name}");
            let ext_msgs = extended_copy_attempt(&mut sock, sql, &ext_ctx);
            assert_eq!(
                ext_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{ext_ctx}: expected [E, Z] without 1/2/G/H/W, got {:?}",
                ext_msgs.iter().map(|m| m.0 as char).collect::<Vec<_>>()
            );
            assert_eq!(
                error_field(&ext_msgs[0].1, b'C'),
                Some(*expected_state),
                "{ext_ctx}: SQLSTATE mismatch"
            );
            assert_eq!(ext_msgs[1].1, b"I", "{ext_ctx}: ReadyForQuery must remain I");
        }

        // Multi-statement Simple Query with COPY PROGRAM must still reject upfront
        // with 0A000 without executing SELECT 1 or spawning PROGRAM; Extended Parse
        // rejects multi-statement COPY strings with 42601.
        let q_prog_ctx = format!("{label}/Q/multi_stmt_before_copy_program");
        let q_prog_msgs = simple_query_checked(&mut sock, &multi_stmt_program_sql, &q_prog_ctx);
        assert_eq!(
            q_prog_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z'],
            "{q_prog_ctx}: expected [E, Z], got {:?}",
            q_prog_msgs.iter().map(|m| m.0 as char).collect::<Vec<_>>()
        );
        assert_eq!(error_field(&q_prog_msgs[0].1, b'C'), Some("0A000"));
        assert_eq!(q_prog_msgs[1].1, b"I");

        for (case_name, sql) in [
            (
                "multi_stmt_after_copy",
                "COPY public.pg_copy_01_probe TO STDOUT; SELECT 1",
            ),
            ("multi_stmt_before_copy_program", multi_stmt_program_sql.as_str()),
        ] {
            let ext_ctx = format!("{label}/Ext/{case_name}");
            let ext_msgs = extended_copy_attempt(&mut sock, sql, &ext_ctx);
            assert_eq!(
                ext_msgs.iter().map(|m| m.0).collect::<Vec<_>>(),
                vec![b'E', b'Z'],
                "{ext_ctx}: expected [E, Z] without 1/2/G/H/W, got {:?}",
                ext_msgs.iter().map(|m| m.0 as char).collect::<Vec<_>>()
            );
            assert_eq!(error_field(&ext_msgs[0].1, b'C'), Some("42601"));
            assert_eq!(ext_msgs[1].1, b"I");
        }

        // Unexpected frontend COPY frames (d/c/f) outside COPY mode must reject
        // with 0A000 and recover on Sync without sending G/H/W.
        for (tag, payload) in [
            (b'd', b"1\tx\n".as_slice()),
            (b'c', b"".as_slice()),
            (b'f', b"abort\0".as_slice()),
        ] {
            send_msg(&mut sock, tag, payload);
            send_msg(&mut sock, b'S', b"");
            let msgs = read_until_ready_forbid_copy_start(
                &mut sock,
                &format!("{label}/unexpected_{}", tag as char),
            );
            assert_eq!(msgs.iter().map(|m| m.0).collect::<Vec<_>>(), vec![b'E', b'Z']);
            assert_eq!(error_field(&msgs[0].1, b'C'), Some("0A000"));
            assert_eq!(msgs[1].1, b"I");
        }

        // Connection must stay healthy after all rejections.
        let health = simple_query_checked(&mut sock, "SELECT 1", &format!("{label}/health"));
        assert_eq!(
            health.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'T', b'D', b'C', b'Z']
        );
        assert_eq!(health.last().unwrap().1, b"I");

        send_msg(&mut sock, b'X', b"");
        let mut eof = [0u8; 1];
        assert_eq!(sock.read(&mut eof).unwrap(), 0);
    }

    // Prove zero filesystem or process execution side effects.
    assert!(
        !file_probe.exists(),
        "rejected COPY file must never be created: {}",
        file_probe.display()
    );
    assert!(
        !prog_probe.exists(),
        "rejected COPY PROGRAM must never execute: {}",
        prog_probe.display()
    );

    // Explicit transaction I -> T -> E -> ROLLBACK -> I recovery on both Q and Extended.
    for mode in ["Q", "Ext"] {
        let begin = simple_query_checked(&mut conn_a, "BEGIN", &format!("tx_{mode}_begin"));
        assert_eq!(begin.last().unwrap().1, b"T");
        let ins = simple_query_checked(
            &mut conn_a,
            "INSERT INTO public.pg_copy_01_probe VALUES (2, 'uncommitted')",
            &format!("tx_{mode}_insert"),
        );
        assert_eq!(ins[0].0, b'C');
        assert_eq!(ins.last().unwrap().1, b"T");

        let bad_copy = format!("COPY public.pg_copy_01_probe FROM '{file_probe_str}'");
        let rej = if mode == "Q" {
            simple_query_checked(&mut conn_a, &bad_copy, "tx_Q_copy_reject")
        } else {
            extended_copy_attempt(&mut conn_a, &bad_copy, "tx_Ext_copy_reject")
        };
        assert_eq!(rej.iter().map(|m| m.0).collect::<Vec<_>>(), vec![b'E', b'Z']);
        assert_eq!(error_field(&rej[0].1, b'C'), Some("0A000"));
        assert_eq!(rej[1].1, b"E", "tx_{mode}: failed COPY inside T must enter E");

        // Subsequent valid COPY inside aborted transaction E must return 25P02 without G/H/W.
        let aborted = if mode == "Q" {
            simple_query_checked(
                &mut conn_a,
                "COPY public.pg_copy_01_probe FROM STDIN WITH (FORMAT text)",
                "tx_Q_aborted_copy",
            )
        } else {
            extended_copy_attempt(
                &mut conn_a,
                "COPY public.pg_copy_01_probe FROM STDIN WITH (FORMAT text)",
                "tx_Ext_aborted_copy",
            )
        };
        assert_eq!(
            aborted.iter().map(|m| m.0).collect::<Vec<_>>(),
            vec![b'E', b'Z']
        );
        assert_eq!(error_field(&aborted[0].1, b'C'), Some("25P02"));
        assert_eq!(aborted[1].1, b"E");

        let rb = simple_query_checked(&mut conn_a, "ROLLBACK", &format!("tx_{mode}_rollback"));
        assert_eq!(rb[0], (b'C', b"ROLLBACK\0".to_vec()));
        assert_eq!(rb.last().unwrap().1, b"I");
    }

    // Independent observer B must see only the original committed seed row.
    let observe = simple_query_checked(
        &mut conn_b,
        "SELECT id, v FROM public.pg_copy_01_probe ORDER BY id",
        "observer_b_check",
    );
    assert_eq!(
        observe.iter().map(|m| m.0).collect::<Vec<_>>(),
        vec![b'T', b'D', b'C', b'Z']
    );
    assert_eq!(observe[2], (b'C', b"SELECT 1\0".to_vec()));

    // Clean up fixture table outside transaction and verify service resources return to (0, 0, 0).
    let drop_msgs = simple_query_checked(
        &mut conn_a,
        "DROP TABLE public.pg_copy_01_probe",
        "cleanup_drop",
    );
    assert_eq!(drop_msgs[0].0, b'C');
    assert_eq!(drop_msgs.last().unwrap().1, b"I");

    for sock in [&mut conn_a, &mut conn_b] {
        send_msg(sock, b'X', b"");
        let mut eof = [0u8; 1];
        assert_eq!(sock.read(&mut eof).unwrap(), 0);
    }
    service.close();
    assert_eq!(service.resource_counts(), (0, 0, 0));
}
