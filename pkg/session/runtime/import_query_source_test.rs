// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::*;

#[test]
fn port_964af3fa46_capture_restore_session_states() {
    let (domain, submit) = crate::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    for sql in [
        "create database test",
        "use test",
        "create table query_src(i bigint)",
        "create table unused_target(i bigint)",
        "set cte_max_recursion_depth=5, tidb_mem_quota_query=1048576, @v=1",
        "begin",
    ] {
        submit.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let q = submit
        .CaptureImportQuerySource("import into unused_target from select i from query_src")
        .unwrap();
    assert_eq!(q.Tables.len(), 1);
    assert_eq!(q.SessionStates.SystemVars["cte_max_recursion_depth"], "5");
    assert_eq!(q.SessionStates.UserVars["v"].GetInt64(), 1);
    assert!(!q.SessionStates.SystemVars["timestamp"].is_empty());
    let worker = crate::runtime::ConcreteSession::new(domain);
    q.RestoreStates(&worker).unwrap();
    assert_eq!(
        worker.select_variable("timestamp", true).unwrap(),
        q.SessionStates.SystemVars["timestamp"]
    );
    let mut sets = worker
        .execute("select @v, @@cte_max_recursion_depth, database()")
        .unwrap();
    assert_eq!(sets[0].next_row().unwrap().unwrap(), vec!["1", "5", "test"]);
    submit.execute("rollback").unwrap();
}

#[test]
fn test_import_query_worker_executes_captured_snapshot() {
    let (domain, submit) = port_964af3fa46_setup();
    submit
        .execute("insert into query_src values (1),(2),(3)")
        .unwrap();
    submit.SetInMViewMaintenance(true);
    let statement = "import into unused_target from select i from query_src order by i";
    let source = Arc::new(submit.CaptureImportQuerySource(statement).unwrap());
    assert!(source.InMViewMaintenance);

    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let output = astersql_dxf_importinto::QueryChunkSender::New(
        sender,
        astersql_resourcemanager_pool_workerpool::Context::background(),
    );
    let runner = super::import_query::ImportQueryWorkerRunner::new(domain);
    astersql_dxf_importinto::ImportQueryRunner::RunImportQuery(
        &runner,
        astersql_dxf_framework_taskexecutor_execute::Context::default(),
        source,
        statement,
        1,
        1 << 20,
        output,
    )
    .unwrap();
    let chunks = receiver.into_iter().collect::<Vec<_>>();
    assert_eq!(
        chunks.iter().map(|chunk| chunk.rows.len()).sum::<usize>(),
        3
    );
    assert_eq!(chunks[0].row_id_offset, 0);
}

fn port_964af3fa46_setup() -> (std::sync::Arc<Domain>, crate::runtime::ConcreteSession) {
    let (domain, session) = crate::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    for sql in [
        "create database test",
        "use test",
        "create table query_src(i bigint)",
        "create table unused_target(i bigint)",
    ] {
        session
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    EnableMockDDLForTest(&domain).unwrap();
    (domain, session)
}

#[test]
fn port_964af3fa46_source_tables_and_rejections() {
    let (domain, s) = port_964af3fa46_setup();
    for sql in [
        "create table query_other(i int)",
        "create temporary table query_tmp(i int)",
        "create global temporary table query_gtmp(i int) on commit delete rows",
        "create sequence query_seq",
    ] {
        s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    s.state.borrow_mut().runaway_resource_group_name = Some("rg1".into());
    let q = s.CaptureImportQuerySource("import into unused_target from (select i from query_src union all select i from query_other)").unwrap();
    assert_eq!(q.Tables.len(), 2);
    assert_eq!(q.SessionStates.ResourceGroupName, "rg1");
    let names: Vec<_> = q
        .Tables
        .iter()
        .map(|src| {
            domain
                .info_schema()
                .TableByID(src.ID)
                .unwrap()
                .Meta()
                .name
                .lower
                .clone()
        })
        .collect();
    assert!(names.contains(&"query_src".to_owned()) && names.contains(&"query_other".to_owned()));
    for (select, expected) in [
        ("select * from query_tmp", "temporary source tables"),
        ("select * from query_gtmp", "temporary source tables"),
        ("select nextval(query_seq)", "sequences"),
        ("select lastval(query_seq)", "sequences"),
        ("select setval(query_seq,1)", "sequences"),
        ("select 1 from query_seq", "sequences"),
        (
            "select table_name from information_schema.tables",
            "virtual source tables",
        ),
        (
            "select variable_name from performance_schema.session_variables",
            "virtual source tables",
        ),
        (
            "select i from query_src where i in (select 1 from information_schema.processlist)",
            "virtual source tables",
        ),
        ("select ? from query_src", "unexpected '?'"),
        (
            "select i from query_src as of timestamp now(6)",
            "stale reads",
        ),
    ] {
        let result =
            s.CaptureImportQuerySource(&format!("import into unused_target from {select}"));
        let error = result.err().unwrap_or_else(|| panic!("accepted {select}"));
        assert!(error.to_string().contains(expected), "{select}: {error}");
        if expected != "unexpected '?'" {
            assert!(
                error.to_string().contains("[planner:1235]"),
                "preserve Go unsupported error: {error}"
            );
        }
        assert!(!s.mdl_autocommit_write.get(), "error cleanup");
    }
}

#[test]
fn port_964af3fa46_views_snapshot_and_temporary_shadow() {
    let (domain, s) = port_964af3fa46_setup();
    for sql in [
        "create database query_view_db",
        "create table query_view_db.base(i int)",
        "create table query_cached(i int)",
        "alter table query_cached cache",
        "use query_view_db",
        "create view inner_v as select i from base",
        "use test",
        "create view outer_v(i) as select i from query_view_db.base",
    ] {
        s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // The existing CREATE VIEW bootstrap supports only SelectStmt. Persist
    // the original Go UNION view definition using real metadata, retaining the
    // actual parser, view resolver, planner and snapshot reader under test.
    port_964af3fa46_update_table(&domain, "outer_v", |table| {
        table.View.as_mut().unwrap().SelectStmt = "create view outer_v as select i from query_view_db.inner_v union all select i from query_cached".into();
    });
    let q = s
        .CaptureImportQuerySource("import into unused_target from select * from outer_v")
        .unwrap();
    assert_eq!(q.Tables.len(), 4);
    let names: BTreeSet<_> = q
        .Tables
        .iter()
        .map(|table| {
            let schema = domain.info_schema();
            format!(
                "{}.{}",
                schema.SchemaByID(table.DBID).unwrap().name.lower,
                schema.TableByID(table.ID).unwrap().Meta().name.lower
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            "test.outer_v",
            "query_view_db.inner_v",
            "query_view_db.base",
            "test.query_cached"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    let schema = domain
        .storage()
        .with_storage(|store| q.BuildMinimalInfoSchema(store, domain.info_schema().as_ref()))
        .unwrap();
    assert_eq!(schema.SchemaMetaVersion(), q.SchemaVersion);
    for src in &q.Tables {
        let model = schema.TableByID(src.ID).unwrap().ModelMeta().unwrap();
        assert_eq!(model.Revision, src.Revision);
        assert_eq!(
            model.TableCacheStatusType,
            astersql_meta_model::TableCacheStatusDisable
        );
    }
    assert!(
        schema
            .TableByName(&"test".into(), &"unused_target".into())
            .is_err()
    );
    let mut changed = q.clone();
    changed.Tables[0].Revision += 1;
    assert!(
        domain
            .storage()
            .with_storage(
                |store| changed.BuildMinimalInfoSchema(store, domain.info_schema().as_ref())
            )
            .err()
            .unwrap()
            .contains("changed before the import query snapshot")
    );
    for sql in [
        "create table query_shadowed(i int)",
        "create view query_shadowed_v as select i from query_shadowed",
    ] {
        s.execute(sql).unwrap();
    }
    let physical = s
        .resolve_runtime_table("test", "query_shadowed")
        .unwrap()
        .ID;
    s.execute("create temporary table query_shadowed(i int)")
        .unwrap();
    let q = s
        .CaptureImportQuerySource("import into unused_target from select * from query_shadowed_v")
        .unwrap();
    assert_eq!(q.Tables.len(), 2);
    assert!(q.Tables.iter().any(|t| t.ID == physical));
}

#[test]
fn port_964af3fa46_transaction_schema_and_mdl_revision() {
    struct RestoreMDL(bool);
    impl Drop for RestoreMDL {
        fn drop(&mut self) {
            astersql_sessionctx_vardef::SetEnableMDL(self.0);
        }
    }
    let _restore = RestoreMDL(astersql_sessionctx_vardef::IsMDLEnabled());
    astersql_sessionctx_vardef::SetEnableMDL(true);
    let (domain, s) = port_964af3fa46_setup();
    let schema = domain.info_schema();
    let original = schema
        .ModelTableInfoByName(&"test".into(), &"query_src".into())
        .unwrap();
    // Go PrepareTxnCtx retains an immutable catalog without activating a KV
    // transaction. Use that same real catalog as the local prepared context.
    s.state.borrow_mut().transaction_info_schema = Some(schema.clone());
    let ddl = crate::runtime::ConcreteSession::new(domain.clone());
    ddl.execute("alter table test.query_src add column j int default 42")
        .unwrap();
    // Existing ALTER COLUMN metadata does not increment Revision. Persist the
    // post-DDL revision through the canonical metadata transaction, as a fixture
    // for this source's revision-sensitive capture (not a DDL implementation).
    let mut changed = (*domain
        .info_schema()
        .ModelTableInfoByName(&"test".into(), &"query_src".into())
        .unwrap())
    .clone();
    changed.Revision = original.Revision + 1;
    let mut tx = domain
        .storage()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    let mut meta = astersql_meta::TransactionMutator::new(tx.as_mut());
    meta.update_table(changed.DBID, &mut changed).unwrap();
    let version = meta.gen_schema_version().unwrap();
    meta.set_table_schema_diff(
        &astersql_meta_model::group_3::Job {
            schema_id: changed.DBID,
            table_id: changed.ID,
            ..Default::default()
        },
        version,
    )
    .unwrap();
    tx.Commit(&kv::Context::default()).unwrap();
    domain.reload().unwrap();
    let q = s
        .CaptureImportQuerySource("import into unused_target from select i from query_src")
        .unwrap();
    let latest = domain
        .info_schema()
        .ModelTableInfoByName(&"test".into(), &"query_src".into())
        .unwrap();
    assert_eq!(original.Columns.len(), 1);
    assert_eq!(latest.Columns.len(), 2);
    assert!(latest.Revision > original.Revision);
    assert_eq!(q.SchemaVersion, schema.SchemaMetaVersion());
    assert_eq!(q.Tables[0].Revision, latest.Revision);
    assert!(
        s.mdl_tables
            .borrow()
            .values()
            .any(|(_, t)| t.ID == original.ID && t.Revision == latest.Revision)
    );
    domain
        .storage()
        .with_storage(|store| q.BuildMinimalInfoSchema(store, schema.as_ref()))
        .unwrap();
}

#[test]
fn port_964af3fa46_migration_check_and_worker_owned_vars() {
    let (domain, s) = port_964af3fa46_setup();
    s.execute("set @str='001', @v=1, @max=18446744073709551615")
        .unwrap();
    s.execute("begin").unwrap();
    s.state
        .borrow_mut()
        .last_warnings
        .push(session::SessionWarning::warning(
            "warning of the statement before".into(),
        ));
    assert!(
        s.execute("show session_states")
            .err()
            .unwrap()
            .to_string()
            .contains("active transaction")
    );
    s.state
        .borrow_mut()
        .last_warnings
        .push(session::SessionWarning::warning(
            "warning of the statement before".into(),
        ));
    let mut q = s
        .CaptureImportQuerySource("import into unused_target from select i from query_src")
        .unwrap();
    assert!(!q.SessionStates.Warnings.is_empty());
    assert!(q.SessionStates.Status & 1 != 0);
    for name in astersql_executor_importer::IMPORT_QUERY_WORKER_VARS {
        q.SessionStates
            .SystemVars
            .insert((*name).into(), "invalid-worker-owned-value".into());
    }
    q.SessionStates
        .SystemVars
        .insert("tidb_redact_log".into(), "ON".into());
    q.SessionStates.ResourceGroupName = "rg1".into();
    assert_eq!(q.SessionStates.UserVars["max"].GetUint64(), u64::MAX);
    let encoded = serde_json::to_string(&q).unwrap();
    let q: astersql_executor_importer::QuerySource = serde_json::from_str(&encoded).unwrap();
    let worker = ConcreteSession::new(domain.clone());
    worker.execute("set tidb_mem_quota_query=2097152").unwrap();
    let quota = worker
        .session_vars
        .GetHintSystemVar("tidb_mem_quota_query")
        .unwrap();
    q.RestoreStates(&worker).unwrap();
    assert_eq!(
        worker
            .session_vars
            .GetHintSystemVar("tidb_mem_quota_query")
            .unwrap(),
        quota
    );
    assert!(worker.state.borrow().transaction.is_none());
    assert!(worker.state.borrow().last_warnings.is_empty());
    assert!(worker.state.borrow().string_user_variables.contains("str"));
    assert_eq!(worker.state.borrow().user_variables["str"], "001");
    assert_eq!(
        worker.state.borrow().user_variables["max"],
        u64::MAX.to_string()
    );
    assert_eq!(
        worker.state.borrow().runaway_resource_group_name.as_deref(),
        Some("rg1")
    );
    assert_eq!(q.SessionStates.Status & 1, 1);
    assert!(!q.SessionStates.Warnings.is_empty());
    s.execute("rollback").unwrap();
    s.execute("select get_lock('query_capture_lock',0)")
        .unwrap();
    assert!(
        s.execute("show session_states")
            .err()
            .unwrap()
            .to_string()
            .contains("advisory locks")
    );
    s.CaptureImportQuerySource("import into unused_target from select i from query_src")
        .unwrap();
    s.execute("select release_all_locks()").unwrap();
    s.execute("create temporary table migration_tmp(i int)")
        .unwrap();
    assert!(
        s.execute("show session_states")
            .err()
            .unwrap()
            .to_string()
            .contains("local temporary tables")
    );
}

fn port_964af3fa46_update_table(
    domain: &Arc<Domain>,
    name: &str,
    update: impl FnOnce(&mut astersql_meta_model::TableInfo),
) {
    let mut table = (*domain
        .info_schema()
        .ModelTableInfoByName(&"test".into(), &name.into())
        .unwrap())
    .clone();
    update(&mut table);
    let mut tx = domain
        .storage()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    let mut meta = astersql_meta::TransactionMutator::new(tx.as_mut());
    meta.update_table(table.DBID, &mut table).unwrap();
    let version = meta.gen_schema_version().unwrap();
    meta.set_table_schema_diff(
        &astersql_meta_model::group_3::Job {
            schema_id: table.DBID,
            table_id: table.ID,
            ..Default::default()
        },
        version,
    )
    .unwrap();
    tx.Commit(&kv::Context::default()).unwrap();
    domain.reload().unwrap();
}

#[test]
fn port_964af3fa46_sql_import_consumes_captured_state() {
    let (_, s) = port_964af3fa46_setup();
    for sql in [
        "insert into query_src values (40)",
        "set @v=2",
        "import into unused_target from select i+@v from query_src with checksum_table='off'",
    ] {
        s.execute(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut sets = s.execute("select i from unused_target").unwrap();
    assert_eq!(sets[0].next_row().unwrap().unwrap(), vec!["42"]);
}

#[test]
fn port_964af3fa46_snapshot_missing_metadata_and_legacy_charsets() {
    let (domain, s) = port_964af3fa46_setup();
    port_964af3fa46_update_table(&domain, "query_src", |t| {
        t.Version = 1;
        t.Charset = "utf8".into();
        t.Collate = "utf8_bin".into();
        t.Columns[0].Version = 1;
        t.Columns[0].SetCharset("utf8".into());
        t.Columns[0].SetCollate("utf8_bin".into());
    });
    let q = s
        .CaptureImportQuerySource("import into unused_target from select i from query_src")
        .unwrap();
    for (upgrade, expected) in [(true, "utf8mb4"), (false, "utf8")] {
        let schema = domain
            .storage()
            .with_storage(|store| {
                q.BuildMinimalInfoSchemaWithCharsetPolicy(
                    store,
                    domain.info_schema().as_ref(),
                    upgrade,
                )
            })
            .unwrap();
        let t = schema
            .TableByID(q.Tables[0].ID)
            .unwrap()
            .ModelMeta()
            .unwrap();
        assert_eq!(t.Charset, expected);
        assert_eq!(t.Columns[0].GetCharset(), expected);
    }
    let mut missing = q.clone();
    missing.Tables[0].DBID = i64::MAX;
    assert!(
        domain
            .storage()
            .with_storage(
                |store| missing.BuildMinimalInfoSchema(store, domain.info_schema().as_ref())
            )
            .err()
            .unwrap()
            .contains("source database")
    );
    let mut missing = q;
    missing.Tables[0].ID = i64::MAX;
    assert!(
        domain
            .storage()
            .with_storage(
                |store| missing.BuildMinimalInfoSchema(store, domain.info_schema().as_ref())
            )
            .err()
            .unwrap()
            .contains("changed before the import query snapshot")
    );
}

#[test]
fn port_964af3fa46_read_committed_uses_statement_snapshot() {
    let (domain, s) = port_964af3fa46_setup();
    s.execute("set transaction_isolation='READ-COMMITTED'")
        .unwrap();
    s.execute("begin").unwrap();
    let start = s.state.borrow().transaction.as_ref().unwrap().StartTS();
    let writer = ConcreteSession::new(domain);
    writer
        .execute("insert into test.query_src values (77)")
        .unwrap();
    let q = s
        .CaptureImportQuerySource("import into unused_target from select i from query_src")
        .unwrap();
    assert!(
        q.ReadTS > start,
        "READ COMMITTED must use a new statement read version"
    );
    s.execute("rollback").unwrap();
}

#[test]
fn test_import_query_plan_execution() {
    // RENAME TABLE updates placement labels even on the mock store.
    if astersql_domain_infosync::getGlobalInfoSyncer().is_err() {
        astersql_domain_infosync::GlobalInfoSyncerInit(
            "import_query_plan_execution".into(),
            Arc::new(|| 1),
            None,
            None,
            None,
            astersql_domain_infosync::Codec::default(),
            false,
            None,
        )
        .unwrap();
    }
    let (domain, submit) = port_964af3fa46_setup();
    submit
        .execute("insert into query_src values (1),(2),(3),(4),(5),(6),(7)")
        .unwrap();
    submit.SetInMViewMaintenance(true);
    for (sql, count) in [
        (
            "import into unused_target from select /*+ STREAM_AGG() RESOURCE_GROUP(rg1) */ count(*) from query_src",
            "7",
        ),
        (
            "import into unused_target from select /*+ RESOURCE_GROUP(rg1) */ (select count(*) from query_renamed)",
            "8",
        ),
    ] {
        submit.state.borrow_mut().runaway_resource_group_name = Some("rg1".into());
        // The task stores source metadata separately from its SQL. Capture the
        // inner SELECT's snapshot without requiring the submitter to evaluate
        // the scalar subquery. The worker receives the full hinted statement.
        let capture_sql = if count == "8" {
            "import into unused_target from select count(*) from query_renamed"
        } else {
            sql
        };
        let q = submit.CaptureImportQuerySource(capture_sql).unwrap();
        assert_ne!(q.SchemaVersion, 0);
        if count == "7" {
            submit.execute("insert into query_src values (9)").unwrap();
            submit
                .execute("rename table query_src to query_renamed")
                .unwrap();
        }
        for (next_gen, expected) in [(true, "default"), (false, "rg1")] {
            let mut worker = ConcreteSession::new(domain.clone());
            for _ in 0..2 {
                let selected = worker
                    .execute_worker_select(&q, sql, 1, 1 << 20, next_gen)
                    .unwrap();
                assert_eq!(selected.rows.len(), 1);
                assert_eq!(
                    selected.rows[0][&selected.columns[0]].as_deref(),
                    Some(count)
                );
                assert_eq!(worker.state.borrow().resource_group_name, expected);
                assert_eq!(worker.cop_resource_group_name(), expected);
                assert_eq!(
                    worker.WithSessionVars(|v| v.StmtCtx.ResourceGroupName.clone()),
                    expected
                );
                assert_eq!(q.SessionStates.ResourceGroupName, "rg1");
                assert_eq!(
                    worker
                        .state
                        .borrow()
                        .import_query_schema
                        .as_ref()
                        .unwrap()
                        .SchemaMetaVersion(),
                    q.SchemaVersion
                );
            }
        }
    }
}

#[test]
fn raw_import_sql_observes_owner_group_and_terminal_summary() {
    let (domain, mut session) =
        crate::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    if !astersql_config_kerneltype::IsNextGen() {
        for sql in ["show raw import jobs", "show raw import job 41"] {
            let error = session
                .execute(sql)
                .err()
                .expect("classic kernel should reject RAW");
            assert!(error.to_string().contains("1235"));
        }
        return;
    }
    session
        .execute("create database if not exists mysql")
        .unwrap();
    session
        .execute(astersql_meta_metadef::CreateTiDBImportJobsTable)
        .unwrap();
    session.execute(r#"insert into mysql.tidb_import_jobs
(id,create_time,table_schema,table_name,table_id,created_by,group_key,parameters,source_file_size,status,step,summary)
values (41,'2024-01-01 00:00:00','test','t',42,'owner@%','g','{"file-location":"s3://bucket/file"}',100,'finished','','{"row-count":9}'),
(42,'2024-01-01 00:00:00','test','t',42,'other@%','g','{}',100,'pending','',null),
(43,'2024-01-01 00:00:00','test','t',42,'owner@%','','{}',100,'pending','',null)"#).unwrap();
    session.SetAuthenticatedUser("owner".into(), false);
    let mut result = session
        .execute("show raw import jobs where group_key='g'")
        .unwrap()
        .remove(0);
    assert_eq!(result.Columns(), ["Job_ID", "Group_Key", "Raw_Stats"]);
    assert_eq!(
        result.result_fields()[2].as_ref().unwrap().column.GetType(),
        astersql_parser_mysql::r#type::TypeJSON
    );
    let row = result.Next().unwrap().unwrap();
    assert!(result.Next().unwrap().is_none());
    assert_eq!(row[..2], ["41", "g"]);
    let json: serde_json::Value = serde_json::from_str(&row[2]).unwrap();
    assert_eq!(json["imported_rows"], 9);
    assert_eq!(json["status_category"], "terminal");
    assert_eq!(json["data_source"], "s3://bucket/file");
    assert_eq!(
        session.execute("show raw import job 41").unwrap()[0]
            .Next()
            .unwrap()
            .unwrap(),
        row
    );
    assert!(session.execute("show raw import job 42").is_err());
    let null = session
        .execute("show raw import jobs where group_key is null")
        .unwrap()[0]
        .Next()
        .unwrap()
        .unwrap();
    assert_eq!(null[0], "43");
    assert_eq!(null[1], crate::runtime::CONCRETE_NULL_VALUE);
    drop(domain);
}

#[test]
fn test_capture_query_source_memory_tables() {
    let (_, submit) = port_964af3fa46_setup();
    {
        let mut state = submit.state.borrow_mut();
        state.resource_group_name = "rg1".into();
        state.runaway_resource_group_name = Some("statement_group".into());
    }
    assert_eq!(
        submit
            .CaptureQueryImportStates()
            .unwrap()
            .0
            .ResourceGroupName,
        "rg1"
    );
    submit.execute("begin").unwrap();
    for query in [
        "select table_name from information_schema.tables",
        "select id from information_schema.cluster_processlist",
    ] {
        let err = submit
            .CaptureImportQuerySource(&format!("import into unused_target from {query}"))
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("virtual source tables in IMPORT INTO FROM SELECT"),
            "{err}"
        );
    }
    submit.execute("rollback").unwrap();
}

#[test]
fn test_import_query_plan_execution_column_count() {
    let (domain, submit) = port_964af3fa46_setup();
    submit.execute("insert into query_src values (1)").unwrap();
    let source = Arc::new(
        submit
            .CaptureImportQuerySource("import into unused_target from select i from query_src")
            .unwrap(),
    );
    let runner = super::import_query::ImportQueryWorkerRunner::new(domain);
    for filter in ["", " where 1=0"] {
        for (projection, expected, actual) in [
            ("i", 2, 1),
            ("i, i+1, i+2", 2, 3),
            ("i", 1, 1),
            ("i, 42", 2, 2),
        ] {
            let sql = format!(
                "import into unused_target from (select {projection} from query_src{filter})"
            );
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let result = astersql_dxf_importinto::ImportQueryRunner::RunImportQuery(
                &runner,
                Default::default(),
                source.clone(),
                &sql,
                expected,
                1 << 20,
                astersql_dxf_importinto::QueryChunkSender::New(
                    sender,
                    astersql_resourcemanager_pool_workerpool::Context::background(),
                ),
            );
            if expected != actual {
                let err = result.unwrap_err();
                assert!(
                    err.to_string().contains(&format!(
                        "import query returns {actual} columns, but the target expects {expected}"
                    )),
                    "{sql}: {err}"
                );
            } else {
                result.unwrap();
            }
            assert_eq!(
                receiver.into_iter().count(),
                usize::from(expected == actual && filter.is_empty()),
                "{sql}"
            );
        }
    }
}

#[test]
fn test_import_query_step_explicit_input_fields() {
    let (domain, submit) = port_964af3fa46_setup();
    for sql in [
        "create table grouped_src(g int, v int)",
        "create table query_dst(g int primary key, s bigint, extra int)",
        "insert into grouped_src values (1, 2), (1, 3), (2, 7)",
    ] {
        submit.execute(sql).unwrap();
    }
    let sql = "import into query_dst(g,s) from (select g, sum(v) from grouped_src group by g) with thread=2";
    let source = Arc::new(submit.CaptureImportQuerySource(sql).unwrap());
    let table = domain.table_by_name("test", "query_dst").unwrap();
    assert_eq!(table.Columns.len(), 3);
    let args = astersql_executor_importer::ASTArgsFromStmt(sql).unwrap();
    let adapter = astersql_planner_core_operator_physicalop::MetadataTableAdapter::New(&table);
    let (fields, _) =
        astersql_executor_importer::buildFieldMappings(&adapter, &args.ColumnsAndUserVars).unwrap();
    assert_eq!(fields.len(), 2);
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    astersql_dxf_importinto::ImportQueryRunner::RunImportQuery(
        &super::import_query::ImportQueryWorkerRunner::new(domain),
        Default::default(),
        source,
        sql,
        fields.len(),
        1 << 20,
        astersql_dxf_importinto::QueryChunkSender::New(
            sender,
            astersql_resourcemanager_pool_workerpool::Context::background(),
        ),
    )
    .unwrap();
    let rows = receiver
        .into_iter()
        .flat_map(|chunk| chunk.rows)
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.len() == 2));

    use astersql_dxf_importinto as dxf;
    use astersql_executor_importer as importer;
    use astersql_lightning_backend_encode::{Context, Datum, EncodingConfig};
    use astersql_objstore_storeapi::{Context as StoreContext, StorageRef};
    let config = EncodingConfig {
        Table: Some(Arc::new(
            importer::NewTableDefinitionFromMeta(&table).unwrap(),
        )),
        UseIdentityAutoRowID: true,
        ..Default::default()
    };
    let mut encoder = importer::NewTableKVEncoderFromMeta(
        &config,
        &table,
        Arc::new(importer::CanonicalImportDatumConverter(
            astersql_types::StrictContext.Flags(),
        )),
    )
    .unwrap();
    let store: StorageRef = Arc::new(astersql_objstore::azblob::MemoryStorage::default());
    let summaries = Arc::new(dxf::GlobalWriterSummaries::default());
    let mut worker = dxf::BuildGlobalChunkWorker(
        Context::default(),
        1,
        6,
        "query",
        store.clone(),
        vec![],
        Default::default(),
        importer::OnDupKeyModeCapture,
        1024,
        1024,
        512,
        512,
        None,
        summaries.clone(),
    );
    for (i, row) in rows.into_iter().enumerate() {
        let mut values = vec![Datum::Null; table.Columns.len()];
        for (field, value) in fields.iter().zip(row) {
            values[field.Column.as_ref().unwrap().ColumnInfo.Offset as usize] = value;
        }
        let pairs = encoder.Encode(&values, i as i64 + 1).unwrap();
        let data = astersql_lightning_backend_kv::MakeRowsFromKvPairs(
            pairs
                .Pairs
                .into_iter()
                .filter(|p| astersql_tablecodec::IsRecordKey(&p.key))
                .collect(),
        );
        worker
            .dataWriter
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .AppendRows(&Context::default(), &[], data.as_ref())
            .unwrap();
    }
    worker.Close().unwrap();
    let output = dxf::ImportStepMeta {
        SortedDataMeta: Some(summaries.data_meta()),
        ..Default::default()
    };
    let ctx = StoreContext::default();
    store
        .WriteFile(&ctx, "query/6/meta", &output.Marshal().unwrap())
        .unwrap();
    let output =
        dxf::ImportStepMeta::Unmarshal(&store.ReadFile(&ctx, "query/6/meta").unwrap()).unwrap();
    assert_eq!(output.SortedDataMeta.unwrap().TotalKVCnt, 2);
}
