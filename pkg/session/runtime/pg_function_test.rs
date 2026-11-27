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
