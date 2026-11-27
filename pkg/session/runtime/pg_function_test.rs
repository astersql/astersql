// Copyright 2026 AsterSQL.

use super::*;

#[test]
fn cat61_definition_persistence() {
    const SCHEMA: &str = "cat61_defs";
    const NAME: &str = "cat61_add";
    let (domain, native) = CreateAnalyzeSession().unwrap();
    native.pg_register_bootstrap_role().unwrap();
    native.execute("CREATE DATABASE cat61_other").unwrap();
    let connect = |domain: &Arc<Domain>| {
        ConcreteSession::new_with_dialect(domain.clone(), ast::SqlDialect::PostgreSQL)
    };
    let root = connect(&domain);
    root.pg_initialize_standard_schema().unwrap();
    root.pg_schema_command(&PgSchemaCommand::Create(SCHEMA.into()))
        .unwrap();
    let login = |name: &str| {
        root.pg_role_command(&PgRoleCommand::Create {
            name: name.into(),
            can_login: true,
        })
        .unwrap();
        let mut session = connect(&domain);
        session
            .AuthenticateUserForTest(&astersql_parser_auth::parser::auth::auth::UserIdentity {
                username: name.into(),
                hostname: "localhost".into(),
                ..Default::default()
            })
            .unwrap();
        session
    };
    let owner = login("cat61_def_owner");
    let reader = login("cat61_def_reader");
    let grant = |grantee: &str, privileges: &str| {
        root.pg_schema_command(&PgSchemaCommand::Privileges {
            schema: SCHEMA.into(),
            grantee: grantee.into(),
            public: false,
            privileges: privileges.into(),
            grant: true,
            grant_option: false,
            cascade: false,
        })
        .unwrap();
    };
    grant("cat61_def_owner", "USAGE, CREATE");
    grant("cat61_def_reader", "USAGE");
    let stored = |session: &ConcreteSession| session.pg_standard_schema(false).unwrap().unwrap();
    assert!(
        serde_json::to_value(stored(&root))
            .unwrap()
            .get("sql_functions")
            .is_none()
    );
    let spec = PgSqlFunctionSpec {
        argument_type: 23,
        argument_name: Some("a".into()),
        return_type: 23,
        language: "sql".into(),
        security_definer: false,
        source: "\n  SELECT a+1;  \n".into(),
    };
    let oid = owner
        .pg_create_sql_function(SCHEMA, NAME, spec.clone())
        .unwrap();
    let state = |error: SessionError| error.pg_function_error().unwrap().state;
    let snapshot = |session: &ConcreteSession| session.pg_namespace_facts().unwrap();
    let observed = snapshot(&reader);
    let definition = pg_sql_function_definitions(&observed)
        .next()
        .unwrap()
        .clone();
    let owner_id = owner.pg_database_role_id("cat61_def_owner").unwrap();
    let original_database = domain
        .info_schema()
        .SchemaByName(&astersql_infoschema::CiString::new("test"))
        .unwrap()
        .id;
    assert_eq!(definition.oid, oid);
    assert_eq!(definition.database, original_database);
    assert_eq!(
        definition.namespace,
        observed.iter().find(|n| n.name == SCHEMA).unwrap().id
    );
    assert_eq!(definition.name, NAME);
    assert_eq!(definition.owner, owner_id);
    assert_eq!(definition.spec, spec);
    let acl = pg_sql_function_acl(&observed, oid).unwrap().clone();
    assert!(acl.default_acl);
    assert_eq!(
        acl.grants
            .iter()
            .map(|g| (g.grantor, g.grantee, g.privileges, g.grant_options))
            .collect::<Vec<_>>(),
        [(owner_id, owner_id, 1, 0), (owner_id, 0, 1, 0)]
    );

    let before_rejections = serde_json::to_value(stored(&root)).unwrap();
    assert_eq!(
        state(
            reader
                .pg_create_sql_function(SCHEMA, "denied", spec.clone())
                .unwrap_err()
        ),
        "42501"
    );
    assert_eq!(
        state(
            reader
                .pg_drop_sql_function(SCHEMA, NAME, &[23])
                .unwrap_err()
        ),
        "42501"
    );
    assert_eq!(
        state(
            owner
                .pg_create_sql_function(SCHEMA, NAME, spec.clone())
                .unwrap_err()
        ),
        "42723"
    );
    assert_eq!(
        state(owner.pg_drop_sql_function(SCHEMA, NAME, &[20]).unwrap_err()),
        "42883"
    );
    for invalid in [
        PgSqlFunctionSpec {
            return_type: 20,
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            argument_type: 25,
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            language: "internal".into(),
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            security_definer: true,
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            source: "SELECT a, 2".into(),
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            source: "SELECT 1; SELECT 2".into(),
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            source: "SELECT a FROM t".into(),
            ..spec.clone()
        },
        PgSqlFunctionSpec {
            source: "SELECT $2 + 1".into(),
            ..spec.clone()
        },
    ] {
        assert_eq!(
            state(
                owner
                    .pg_create_sql_function(SCHEMA, "invalid", invalid)
                    .unwrap_err()
            ),
            "0A000"
        );
    }
    assert_eq!(
        state(
            root.pg_schema_command(&PgSchemaCommand::Drop(SCHEMA.into()))
                .unwrap_err()
        ),
        "2BP01"
    );
    owner.execute("BEGIN").unwrap();
    assert_eq!(
        state(
            owner
                .pg_create_sql_function(SCHEMA, "in_tx", spec.clone())
                .unwrap_err()
        ),
        "0A000"
    );
    assert_eq!(
        state(owner.pg_drop_sql_function(SCHEMA, NAME, &[23]).unwrap_err()),
        "0A000"
    );
    owner.execute("ROLLBACK").unwrap();
    assert_eq!(
        serde_json::to_value(stored(&root)).unwrap(),
        before_rejections
    );
    let owner_drop = owner
        .pg_create_sql_function(SCHEMA, "owner_drop", spec.clone())
        .unwrap();
    assert_eq!(
        owner
            .pg_drop_sql_function(SCHEMA, "owner_drop", &[23])
            .unwrap(),
        owner_drop
    );
    assert_eq!(pg_sql_function_definitions(&snapshot(&root)).count(), 1);

    let callback = Arc::new(astersql_extension::FunctionDef {
        Name: NAME.into(),
        EvalTp: astersql_extension::types::EvalType(0),
        ArgTps: vec![astersql_extension::types::EvalType(0)],
        EvalIntFunc: Some(Arc::new(|_, _| Ok((0, false)))),
        ..Default::default()
    });
    let register = |schema| {
        root.pg_register_extension_function(
            schema,
            vec![23],
            23,
            "cat61::callback",
            callback.clone(),
        )
    };
    assert_eq!(state(register(SCHEMA).unwrap_err()), "42723");
    let callback_oid = register("public").unwrap();
    let callback_snapshot = snapshot(&root);
    let declarations = pg_extension_declarations(&callback_snapshot);
    assert_eq!(declarations.len(), 1);
    assert_eq!(declarations[0].oid, callback_oid);
    assert_ne!(callback_oid, oid);
    assert_eq!(
        state(
            root.pg_create_sql_function("public", NAME, spec.clone())
                .unwrap_err()
        ),
        "42723"
    );

    root.execute("USE cat61_other").unwrap();
    assert_eq!(pg_sql_function_definitions(&snapshot(&root)).count(), 0);
    assert!(pg_extension_declarations(&snapshot(&root)).is_empty());
    let positional = PgSqlFunctionSpec {
        argument_name: None,
        source: "SELECT $1+1".into(),
        ..spec.clone()
    };
    let other_oid = root
        .pg_create_sql_function("public", NAME, positional.clone())
        .unwrap();
    assert_ne!(other_oid, oid);
    assert_eq!(
        pg_sql_function_definitions(&snapshot(&root))
            .next()
            .unwrap()
            .spec,
        positional
    );

    let storage = domain.storage_handle();
    domain.close();
    let loaded = Arc::new(Domain::new_with_storage_handle(
        storage,
        Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
        astersql_domain::DomainConfig::default(),
    ));
    loaded.reload().unwrap();
    let reopened = connect(&loaded);
    let reloaded = snapshot(&reopened);
    assert_eq!(
        pg_sql_function_definitions(&reloaded).collect::<Vec<_>>(),
        [&definition]
    );
    assert_eq!(pg_sql_function_acl(&reloaded, oid), Some(&acl));
    assert_eq!(
        reopened.pg_drop_sql_function(SCHEMA, NAME, &[23]).unwrap(),
        oid
    );
    let dropped = snapshot(&reopened);
    assert_eq!(pg_sql_function_definitions(&dropped).count(), 0);
    assert!(pg_sql_function_acl(&dropped, oid).is_none());
    assert!(
        stored(&reopened)
            .function_acl_overrides
            .values()
            .all(|acls| !acls.contains_key(&oid))
    );
    assert_eq!(
        state(
            reopened
                .pg_drop_sql_function(SCHEMA, NAME, &[23])
                .unwrap_err()
        ),
        "42883"
    );
    let rebuilt = reopened.pg_create_sql_function(SCHEMA, NAME, spec).unwrap();
    assert_ne!(rebuilt, oid);
    assert_ne!(rebuilt, other_oid);
    reopened.execute("USE cat61_other").unwrap();
    let other_database = snapshot(&reopened);
    let other = pg_sql_function_definitions(&other_database).next().unwrap();
    assert_eq!((other.oid, &other.spec), (other_oid, &positional));
    assert_ne!(other.database, original_database);
    loaded.close();
}

#[test]
fn cat61_scalar_execution() {
    const SCHEMA: &str = "cat61_exec";
    const READER: &str = "cat61_exec_reader";
    let (domain, native) = CreateAnalyzeSession().unwrap();
    native.pg_register_bootstrap_role().unwrap();
    native.execute("CREATE DATABASE cat61_exec_other").unwrap();
    let connect = |domain: &Arc<Domain>| {
        ConcreteSession::new_with_dialect(domain.clone(), ast::SqlDialect::PostgreSQL)
    };
    let root = connect(&domain);
    root.pg_initialize_standard_schema().unwrap();
    root.pg_schema_command(&PgSchemaCommand::Create(SCHEMA.into()))
        .unwrap();
    root.pg_role_command(&PgRoleCommand::Create {
        name: READER.into(),
        can_login: true,
    })
    .unwrap();
    root.pg_schema_command(&PgSchemaCommand::Privileges {
        schema: SCHEMA.into(),
        grantee: READER.into(),
        public: false,
        privileges: "USAGE".into(),
        grant: true,
        grant_option: false,
        cascade: false,
    })
    .unwrap();
    let reader = |domain: &Arc<Domain>| {
        let mut session = connect(domain);
        session
            .AuthenticateUserForTest(&astersql_parser_auth::parser::auth::auth::UserIdentity {
                username: READER.into(),
                hostname: "localhost".into(),
                ..Default::default()
            })
            .unwrap();
        session
    };
    let spec = |argument: Option<&str>, source: &str| PgSqlFunctionSpec {
        argument_type: 23,
        argument_name: argument.map(str::to_owned),
        return_type: 23,
        language: "sql".into(),
        security_definer: false,
        source: source.into(),
    };
    let oid = root
        .pg_create_sql_function(SCHEMA, "add_one", spec(Some("a"), "SELECT a+1"))
        .unwrap();
    root.pg_create_sql_function(SCHEMA, "add_two", spec(None, "SELECT $1+2"))
        .unwrap();
    for (name, body) in [
        ("cat61_constant", "SELECT -2147483648"),
        ("cat61_math", "SELECT -(a * 3) / 2 % 5"),
        ("cat61_zero_divisor", "SELECT 1 % a"),
        ("cat61_intermediate", "SELECT (a + 1) - 1"),
    ] {
        root.pg_create_sql_function(SCHEMA, name, spec(Some("a"), body))
            .unwrap();
    }
    for body in [
        "SELECT cat61_exec.add_one(a)",
        "SELECT generate_series(1, a)",
        "SELECT 2147483648",
    ] {
        let error = root
            .pg_create_sql_function(SCHEMA, "add_one", spec(Some("a"), body))
            .unwrap_err();
        assert_eq!(error.pg_function_error().unwrap().state, "0A000");
    }
    let check = |session: &ConcreteSession, sql: &str, expected: Option<&str>| {
        let mut sets = session.execute(sql).unwrap();
        assert_eq!(
            sets[0].result_fields()[0]
                .as_ref()
                .unwrap()
                .column
                .GetType(),
            astersql_parser_mysql::r#type::TypeLong
        );
        assert_eq!(
            sets[0].next_row().unwrap().unwrap(),
            [expected.unwrap_or(SHOW_NULL_CELL).to_owned()]
        );
        assert!(sets[0].next_row().unwrap().is_none());
        sets[0].close().unwrap();
    };
    let state = |session: &ConcreteSession, sql: &str, expected: &str| {
        let error = session.execute(sql).err().expect(sql);
        assert_eq!(
            error.pg_function_error().map(|pg| pg.state),
            Some(expected),
            "{sql}: {error}"
        );
    };
    let session = reader(&domain);
    check(&session, "SELECT cat61_exec.add_one(40)", Some("41"));
    session.pg_search_path(vec![SCHEMA.into()]);
    check(&session, "SELECT add_two(40)", Some("42"));
    check(&session, "SELECT add_one(NULL)", None);
    state(&session, "SELECT add_one(2147483647)", "22003");
    state(&session, "SELECT add_one('text'::text)", "42883");
    check(&session, "SELECT cat61_constant(NULL)", Some("-2147483648"));
    check(&session, "SELECT cat61_math(7)", Some("0"));
    state(&session, "SELECT cat61_zero_divisor(0)", "22012");
    state(&session, "SELECT cat61_intermediate(2147483647)", "22003");
    check(&session, "SELECT add_two(add_one(39))", Some("42"));
    check(
        &session,
        "SELECT add_one(a) FROM (SELECT 40 AS a) AS input",
        Some("41"),
    );
    check(&session, "SELECT add_one(40) UNION SELECT 41", Some("41"));
    let (statement, count, fields) = session
        .prepare_protocol_statement_with_parameter_types("SELECT add_one(?)", &[23])
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        fields[0].column.GetType(),
        astersql_parser_mysql::r#type::TypeLong
    );
    let mut sets = session
        .execute_protocol_statement(statement, &[ConcretePreparedArgument::Signed(40)])
        .unwrap();
    assert_eq!(sets[0].next_row().unwrap().unwrap(), ["41"]);
    sets[0].close().unwrap();
    session.close_protocol_statement(statement).unwrap();

    let privileges = |grant| PgSchemaCommand::FunctionPrivileges {
        schema: Some(SCHEMA.into()),
        name: "add_one".into(),
        arguments: vec![23],
        grantee: if grant { READER.into() } else { String::new() },
        public: !grant,
        privileges: "EXECUTE".into(),
        grant,
        grant_option: false,
        cascade: false,
    };
    root.pg_schema_command(&privileges(false)).unwrap();
    state(&session, "SELECT add_one(40)", "42501");
    root.pg_schema_command(&privileges(true)).unwrap();
    check(&session, "SELECT add_one(40)", Some("41"));

    let storage = domain.storage_handle();
    domain.close();
    let loaded = Arc::new(Domain::new_with_storage_handle(
        storage,
        Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
        astersql_domain::DomainConfig::default(),
    ));
    loaded.reload().unwrap();
    let admin = connect(&loaded);
    admin.load_diagnostic_metadata_readers().unwrap();
    let reopened = reader(&loaded);
    check(&reopened, "SELECT cat61_exec.add_one(40)", Some("41"));
    admin.execute("USE cat61_exec_other").unwrap();
    admin
        .pg_schema_command(&PgSchemaCommand::Create(SCHEMA.into()))
        .unwrap();
    state(&admin, "SELECT cat61_exec.add_one(40)", "42883");
    admin.execute("USE test").unwrap();
    assert_eq!(
        admin
            .pg_drop_sql_function(SCHEMA, "add_one", &[23])
            .unwrap(),
        oid
    );
    state(&reopened, "SELECT cat61_exec.add_one(40)", "42883");
    let rebuilt = admin
        .pg_create_sql_function(SCHEMA, "add_one", spec(Some("a"), "SELECT a+3"))
        .unwrap();
    assert_ne!(rebuilt, oid);
    check(&reopened, "SELECT cat61_exec.add_one(40)", Some("43"));
    loaded.close();
}
