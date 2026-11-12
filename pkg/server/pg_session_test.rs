// Copyright 2026 AsterSQL.
use crate::pg_session::SessionQuery;
#[test]
fn pg_introspection_namespace_parser_boundaries() {
    for sql in [
        "SET search_path TO public",
        "SET search_path = pg_catalog, public",
        "RESET search_path",
        "SHOW search_path",
    ] {
        assert!(SessionQuery::parse(sql).unwrap().is_some(), "{sql}");
    }
    for sql in [
        "SET search_path TO public; SELECT 1",
        "SET search_path TO NULL",
    ] {
        assert!(SessionQuery::parse(sql).is_err(), "{sql}");
    }
    for sql in [
        "SELECT 'current_schema()'",
        "SELECT current_schema_other()",
        "SELECT pg_catalog.current_schema() AS schema",
        "SELECT current_schema() FROM t",
    ] {
        assert!(SessionQuery::parse(sql).unwrap().is_none(), "{sql}");
    }
}

#[test]
fn date_style_parser_keeps_commands_and_literals_separate() {
    for sql in [
        "SET DateStyle TO 'ISO, DMY'",
        "SET DateStyle = ISO, MDY",
        "SET DateStyle TO YMD",
        "SHOW DateStyle",
        "RESET DateStyle",
        "SET DateStyle = DEFAULT",
    ] {
        assert!(SessionQuery::parse(sql).unwrap().is_some(), "{sql}");
    }
    for sql in [
        "SET DateStyle TO 'ISO, DMY'; SELECT 1",
        "SET DateStyle TO NULL",
        "SHOW DateStyle extra",
        "SET DateStyle TO",
        "SET DateStyle TO ISO,,DMY",
    ] {
        assert!(SessionQuery::parse(sql).is_err(), "{sql}");
    }
    assert!(
        SessionQuery::parse("SELECT 'SET DateStyle TO DMY'")
            .unwrap()
            .is_none()
    );
}

#[test]
fn interval_style_commands() {
    for sql in [
        "SET IntervalStyle TO 'postgres'",
        "SET SESSION IntervalStyle = iso_8601",
        "SET LOCAL IntervalStyle = DEFAULT",
        "SHOW IntervalStyle",
        "RESET IntervalStyle",
    ] {
        assert!(SessionQuery::parse(sql).unwrap().is_some(), "{sql}");
    }
    for (sql, state) in [
        ("SET IntervalStyle='bad'", "22023"),
        ("SET IntervalStyle='default'", "22023"),
        ("SET IntervalStyle = NULL", "22023"),
        ("SHOW IntervalStyle extra", "42601"),
        ("SET IntervalStyle TO", "42601"),
        ("SET IntervalStyle='postgres'; SELECT 1", "42601"),
    ] {
        assert_eq!(SessionQuery::parse(sql).unwrap_err().0, state, "{sql}");
    }
    assert!(
        SessionQuery::parse("SELECT 'SET IntervalStyle=iso_8601'")
            .unwrap()
            .is_none()
    );
}

#[test]
fn search_path_startup_and_reset_preserve_session_state() {
    use crate::pg_session::PgSession;
    for value in [Some("public"), Some("pg_catalog, public"), Some(""), None] {
        assert!(PgSession::from_startup(value).is_ok(), "{value:?}");
    }
    for value in ["public; SELECT 1", "public,,pg_catalog", "NULL", "DEFAULT"] {
        assert!(PgSession::from_startup(Some(value)).is_err(), "{value}");
    }
    for sql in [
        "SET SESSION search_path TO public",
        "SET SESSION search_path = DEFAULT",
    ] {
        assert!(SessionQuery::parse(sql).unwrap().is_some());
    }
    use crate::conn::{CancellationToken, SessionDriver};
    let (domain, _) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let driver = crate::runtime::ConcreteSessionDriver::new_for_test(
        domain,
        crate::runtime::BootstrapAuthMode::InsecureRootOnly,
    );
    let context = driver.open_ctx(91101, 0, 45, "test", None).unwrap();
    let mut pg = PgSession::from_startup(Some("pg_catalog")).unwrap();
    pg.relation_error_position = Some(7);
    pg.error_detail = Some("kept detail");
    pg.function_error_hint = Some("kept hint");
    pg.execute(&SessionQuery::Set(vec!["public".into()]), context.as_ref())
        .unwrap();
    context
        .execute_query("BEGIN", false, &CancellationToken::new())
        .unwrap();
    pg.record_error(context.as_ref());
    // Even a direct reset must not erase failed-transaction bookkeeping.
    pg.execute(&SessionQuery::Reset, context.as_ref()).unwrap();
    assert_eq!(pg.transaction_status(context.as_ref()), b'E');
    context
        .execute_query("ROLLBACK", false, &CancellationToken::new())
        .unwrap();
    assert_eq!(pg.relation_error_position, Some(7));
    assert_eq!(pg.error_detail, Some("kept detail"));
    assert_eq!(pg.function_error_hint, Some("kept hint"));
}

#[test]
fn pg11_30_bounded_startup_options() {
    use crate::pg_session::PgSession;
    for options in [
        "",
        "-c search_path=pg_catalog",
        "-csearch_path=public",
        "--search_path=public",
        "-c search_path=",
        "-c search_path=pg_catalog,\\ public",
        "-c search_path=public -c search_path=pg_catalog",
    ] {
        assert!(
            PgSession::from_startup_options(None, Some(options)).is_ok(),
            "{options}"
        );
    }
    for options in [
        "-c",
        "-x",
        "-c work_mem=1MB",
        "--timezone=UTC",
        "-c search_path=public -c work_mem=1MB",
        "-c search_path=public\\",
        "-c search_path=NULL",
        "-c search_path=public;SELECT",
    ] {
        assert!(
            PgSession::from_startup_options(None, Some(options)).is_err(),
            "{options}"
        );
    }
}

#[test]
fn pg11_30_default_path_retains_set_command_tag() {
    let set = SessionQuery::parse("SET search_path TO DEFAULT")
        .unwrap()
        .unwrap();
    assert_eq!(set.command(), "SET");
    let reset = SessionQuery::parse("RESET search_path").unwrap().unwrap();
    assert_eq!(reset.command(), "RESET");
}

#[test]
fn pg13_033_column_privilege_parser() {
    for privilege in ["SELECT", "INSERT", "UPDATE", "REFERENCES"] {
        for (action, connector) in [("GRANT", "TO"), ("REVOKE", "FROM")] {
            let sql = format!("{action} {privilege}(id) ON public.column_acl {connector} reader");
            assert!(SessionQuery::parse(&sql).unwrap().is_some(), "{sql}");
        }
    }
    assert!(SessionQuery::parse("GRANT DELETE(id) ON public.column_acl TO reader").is_err());
    assert!(
        SessionQuery::parse("GRANT DELETE ON public.column_acl TO reader")
            .unwrap()
            .is_some()
    );
}

#[test]
fn pg13_037_constraint_utility_boundaries() {
    assert_eq!(SessionQuery::parse("CREATE TABLE t(a integer,CONSTRAINT u UNIQUE NULLS NOT DISTINCT(a) DEFERRABLE INITIALLY DEFERRED)").err().unwrap().0,"0A000");
    assert!(
        SessionQuery::parse("CREATE TABLE t(a text DEFAULT 'nulls not distinct')")
            .unwrap()
            .is_none()
    );
    for verb in ["GRANT", "REVOKE"] {
        let suffix = if verb == "GRANT" { "TO" } else { "FROM" };
        assert!(
            SessionQuery::parse(&format!("{verb} TRIGGER ON public.t {suffix} reader"))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            SessionQuery::parse(&format!("{verb} TRIGGER(a) ON public.t {suffix} reader"))
                .err()
                .unwrap()
                .0,
            "0A000"
        );
    }
}

#[test]
fn cat14_06_shared_comment_gate() {
    for target in ["ROLE root", "TABLESPACE pg_default"] {
        for value in ["'库 中文'", "''", "NULL"] {
            let sql = format!("/* gate */ COMMENT ON {target} IS {value};");
            assert_eq!(SessionQuery::parse(&sql).unwrap_err().0, "0A000", "{sql}");
        }
    }
    for target in ["DATABASE comment_db", "SCHEMA public"] {
        for value in ["'库 中文'", "''", "NULL"] {
            assert!(matches!(
                SessionQuery::parse(&format!("COMMENT ON {target} IS {value}")),
                Ok(Some(SessionQuery::SchemaUtility(
                    astersql_session::runtime::PgSchemaCommand::CatalogComment { .. }
                )))
            ));
        }
    }
    assert!(
        SessionQuery::parse("SELECT 'COMMENT ON DATABASE x IS NULL'")
            .unwrap()
            .is_none()
    );
}

#[test]
fn cat14_07_role_parser_boundaries() {
    use astersql_session::runtime::PgRoleCommand;
    for (sql, name, login) in [
        ("CREATE ROLE group_role", "group_role", false),
        ("CREATE USER reader", "reader", true),
        (
            "CREATE ROLE \"A@b'c\" WITH LOGIN NOSUPERUSER NOCREATEDB NOREPLICATION NOBYPASSRLS",
            "A@b'c",
            true,
        ),
    ] {
        assert!(
            matches!(SessionQuery::parse(sql).unwrap(),Some(SessionQuery::RoleUtility(PgRoleCommand::Create {name:n,can_login})) if n==name && can_login==login)
        );
    }
    for (sql, state) in [
        ("CREATE ROLE r WITH", "42601"),
        ("CREATE ROLE r LOGIN NOLOGIN", "42601"),
        ("CREATE ROLE r SUPERUSER", "0A000"),
        ("CREATE ROLE r PASSWORD 'cat14_07_secret'", "0A000"),
        ("DROP ROLE r CASCADE", "0A000"),
        ("CREATE ROLE r; CREATE ROLE other", "0A000"),
    ] {
        let error = SessionQuery::parse(sql).unwrap_err();
        assert_eq!(error.0, state, "{sql}");
        assert!(!error.1.contains("cat14_07_secret"));
    }
}

#[test]
fn cat14_15_type_owner_parser() {
    for kind in ["TYPE", "DOMAIN"] {
        let sql = format!(
            "ALTER {kind} information_schema.sql_identifier OWNER TO \"cat14_15@owner'二\""
        );
        match SessionQuery::parse(&sql).unwrap().unwrap() {
            SessionQuery::SchemaUtility(
                astersql_session::runtime::PgSchemaCommand::TypeOwner {
                    schema,
                    name,
                    owner,
                    domain,
                },
            ) => {
                assert_eq!(domain, kind == "DOMAIN");
                assert_eq!(schema.as_deref(), Some("information_schema"));
                assert_eq!(name, "sql_identifier");
                assert_eq!(owner, "cat14_15@owner'二");
            }
            other => panic!("unexpected parser result: {other:?}"),
        }
    }
    assert!(!matches!(
        SessionQuery::parse("ALTER TYPE sql_identifier OWNER TO root; SELECT 1"),
        Ok(Some(SessionQuery::SchemaUtility(
            astersql_session::runtime::PgSchemaCommand::TypeOwner { .. }
        )))
    ));
}

#[test]
fn cat14_16_function_owner_parser() {
    use astersql_session::runtime::PgSchemaCommand;
    for sql in [
        "ALTER FUNCTION pg_catalog.pg_get_function_arguments(oid) OWNER TO \"cat14_16@owner'二\"",
        "ALTER FUNCTION pg_get_function_arguments(pg_catalog.oid) OWNER TO \"cat14_16@owner'二\";",
    ] {
        match SessionQuery::parse(sql).unwrap().unwrap() {
            SessionQuery::SchemaUtility(PgSchemaCommand::FunctionOwner {
                schema,
                name,
                owner,
            }) => {
                assert!(schema.is_none() || schema.as_deref() == Some("pg_catalog"));
                assert_eq!(name, "pg_get_function_arguments");
                assert_eq!(owner, "cat14_16@owner'二");
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }
    for sql in [
        "ALTER FUNCTION pg_get_function_arguments(text) OWNER TO root",
        "ALTER FUNCTION pg_get_function_arguments(oid,oid) OWNER TO root",
        "ALTER FUNCTION pg_get_function_arguments(oid) OWNER TO root; SELECT 1",
        "ALTER FUNCTION pg_get_function_arguments(oid) OWNER TO root trailing",
    ] {
        assert!(SessionQuery::parse(sql).is_err(), "{sql}");
    }
}

#[test]
fn cat14_28_tablespace_parser() {
    use crate::pg_session::SessionQuery;
    for sql in [
        "CREATE TABLESPACE sp LOCATION '/abs_contract_only'",
        "ALTER TABLESPACE sp RENAME TO renamed",
        "DROP TABLESPACE sp",
        "CREATE TABLE t(id integer) TABLESPACE sp",
        "CREATE UNIQUE INDEX ix ON t(id) TABLESPACE sp",
        "ALTER TABLE t SET TABLESPACE sp",
        "CREATE TABLE t(id integer, PRIMARY KEY(id) USING INDEX TABLESPACE sp)",
    ] {
        let error = SessionQuery::parse(sql).unwrap_err();
        assert_eq!(error.0, "0A000", "{sql}");
    }
    for sql in [
        r#"CREATE TABLE tablespace("tablespace" integer, note text DEFAULT 'TABLESPACE')"#,
        "CREATE TABLE public.tablespace(id integer)",
        "ALTER TABLE t ADD tablespace integer",
        "ALTER TABLE t ADD COLUMN tablespace integer",
        "ALTER TABLE t ALTER tablespace TYPE integer",
        "ALTER TABLE t RENAME TO tablespace",
        "CREATE TABLE t(id integer) /* TABLESPACE sp */",
    ] {
        crate::pg_catalog_query::lex(sql).unwrap();
        assert!(SessionQuery::parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn cat14_29_foreign_object_parser() {
    use crate::pg_session::SessionQuery;
    for sql in [
        "CREATE SERVER s FOREIGN DATA WRAPPER w",
        "CREATE /* boundary */ FOREIGN DATA WRAPPER w OPTIONS (password 'secret_probe')",
        "CREATE FOREIGN TABLE t(id integer) SERVER s",
        "ALTER SERVER s OPTIONS (ADD password 'secret_probe')",
        "ALTER FOREIGN DATA WRAPPER w NO HANDLER",
        "ALTER FOREIGN TABLE t RENAME TO t2",
        "DROP SERVER IF EXISTS s CASCADE",
        "DROP FOREIGN DATA WRAPPER w",
        "DROP FOREIGN TABLE t",
    ] {
        let error = SessionQuery::parse(sql).unwrap_err();
        assert_eq!(error.0, "0A000");
        assert!(!error.1.contains("secret_probe"));
    }
    for sql in [
        "CREATE TABLE server(id integer)",
        "CREATE TABLE public.\"foreign\"(\"server\" integer)",
        "CREATE TABLE t(note text DEFAULT 'CREATE FOREIGN DATA WRAPPER w')",
        "ALTER TABLE t ADD server integer",
        "DROP TABLE server",
        "CREATE TABLE t(id integer) /* CREATE SERVER s */",
    ] {
        crate::pg_catalog_query::lex(sql).unwrap();
        assert!(SessionQuery::parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn cat14_30_policy_parser() {
    use crate::pg_session::SessionQuery;
    for sql in [
        "CREATE POLICY p ON t USING (true)",
        "ALTER POLICY p ON t USING (false)",
        "DROP POLICY IF EXISTS p ON t",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE ONLY public.\"Odd Table\" FORCE ROW LEVEL SECURITY",
        "ALTER TABLE IF EXISTS ONLY public.\"Odd Table\" * ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE t DISABLE ROW LEVEL SECURITY",
        "ALTER TABLE t NO FORCE ROW LEVEL SECURITY",
        "ALTER TABLE t ADD x integer, ENABLE /* boundary */ ROW LEVEL SECURITY",
    ] {
        assert_eq!(SessionQuery::parse(sql).unwrap_err().0, "0A000", "{sql}");
    }
    for sql in [
        "CREATE TABLE policy(security integer)",
        "ALTER TABLE t ADD policy integer",
        "ALTER TABLE t ADD security text DEFAULT 'ENABLE ROW LEVEL SECURITY'",
        "ALTER TABLE t RENAME COLUMN policy TO security",
        "DROP TABLE policy",
        "CREATE TABLE t(x integer) /* CREATE POLICY p ON t */",
        "SELECT 'CREATE POLICY p ON t'",
    ] {
        assert!(SessionQuery::parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn cat14_31_trigger_parser() {
    use crate::pg_session::SessionQuery;
    for sql in [
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
        "CREATE OR REPLACE TRIGGER tr BEFORE INSERT ON t EXECUTE FUNCTION f()",
        "CREATE CONSTRAINT TRIGGER tr AFTER INSERT ON t DEFERRABLE FOR EACH ROW EXECUTE FUNCTION f()",
        "CREATE OR REPLACE CONSTRAINT TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
        "ALTER TRIGGER tr ON t RENAME TO other",
        "ALTER TRIGGER tr ON t DEPENDS ON EXTENSION ext",
        "DROP TRIGGER IF EXISTS tr ON t CASCADE",
        "ALTER TABLE t ENABLE TRIGGER ALL",
        "ALTER TABLE IF EXISTS ONLY public.\"Odd Table\" * ENABLE ALWAYS TRIGGER tr",
        "ALTER TABLE t ENABLE REPLICA TRIGGER tr",
        "ALTER TABLE t DISABLE TRIGGER USER",
        "ALTER TABLE t ADD COLUMN x integer, DISABLE /* boundary */ TRIGGER tr",
    ] {
        assert_eq!(SessionQuery::parse(sql).unwrap_err().0, "0A000", "{sql}");
    }
    for sql in [
        "CREATE TABLE trigger(\"trigger\" integer)",
        "ALTER TABLE t ADD COLUMN trigger text DEFAULT 'ENABLE TRIGGER ALL'",
        "ALTER TABLE t RENAME COLUMN trigger TO other",
        "DROP TABLE trigger",
        "CREATE TABLE t(x integer) /* CREATE TRIGGER tr */",
        "SELECT 'CREATE TRIGGER tr'",
        "GRANT TRIGGER ON public.t TO reader",
    ] {
        assert!(SessionQuery::parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn cat14_59_language_policy_boundary() {
    for sql in [
        "CREATE LANGUAGE sql",
        "ALTER LANGUAGE internal RENAME TO other",
        "GRANT USAGE ON LANGUAGE internal TO reader",
        "REVOKE ALL ON LANGUAGE internal FROM PUBLIC",
    ] {
        assert_eq!(SessionQuery::parse(sql).unwrap_err().0, "0A000", "{sql}");
    }
    assert!(matches!(
        SessionQuery::parse("ALTER LANGUAGE internal OWNER TO root"),
        Ok(Some(SessionQuery::SchemaUtility(_)))
    ));
    for sql in [
        "ALTER ROLE root SET astersql.bootstrap_policy TO 'unsupported'",
        "ALTER DATABASE test SET astersql.legacy_acl_policy TO 'default_public'",
    ] {
        assert_eq!(SessionQuery::parse(sql).unwrap_err().0, "0A000", "{sql}");
    }
}
