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

use super::mview_refresh::RefreshMaterializedViewExec;
use super::normal_ddl_fixture::Fixture;
use super::*;
use astersql_executor::mview_refresh_steps::{ObserveStep, StepObserver};
use std::time::{Duration, SystemTime};

pub(super) fn query(session: &ConcreteSession, sql: &str) -> Vec<Vec<String>> {
    let mut sets = session
        .execute(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    let Some(mut set) = sets.pop() else {
        return vec![];
    };
    let mut rows = Vec::new();
    while let Some(row) = set.next_row().unwrap() {
        rows.push(row);
    }
    set.close().unwrap();
    rows
}
pub(super) fn save_meta(f: &Fixture, mut table: astersql_meta_model::TableInfo) {
    let mut transaction = f
        .domain
        .storage()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    let mut metadata = astersql_meta::TransactionMutator::new(transaction.as_mut());
    metadata.update_table(f.db, &mut table).unwrap();
    let version = metadata.gen_schema_version().unwrap();
    metadata
        .set_table_schema_diff(
            &astersql_meta_model::group_3::Job {
                schema_id: f.db,
                table_id: table.ID,
                ..Default::default()
            },
            version,
        )
        .unwrap();
    transaction.Commit(&kv::Context::default()).unwrap();
    f.domain.force_full_reload_for_test().unwrap();
}
pub(super) fn fixture() -> (Fixture, ConcreteSession) {
    fixture_definition(
        "CREATE TABLE src_runtime (id int primary key,g int not null,v int not null)",
        "(1,1,10),(2,1,20),(3,2,30)",
        "CREATE TABLE mv_runtime (g int not null,s decimal(65,0) not null,cnt bigint not null)",
        "SELECT g,SUM(v),COUNT(*) FROM test.src_runtime GROUP BY g",
    )
}
pub(super) fn fixture_definition(
    base_ddl: &str,
    initial_rows: &str,
    mv_ddl: &str,
    definition: &str,
) -> (Fixture, ConcreteSession) {
    let f = Fixture::new();
    BootstrapCanonicalDomain(f.domain.clone()).unwrap();
    f.domain.set_stats_updating(true);
    let session = ConcreteSession::new(f.domain.clone());
    query(&session, "USE test");
    query(&session, "SET tidb_mview_enable=ON");
    query(&session, base_ddl);
    query(
        &session,
        &format!("INSERT INTO src_runtime VALUES {initial_rows}"),
    );
    query(
        &session,
        "CREATE MATERIALIZED VIEW LOG ON src_runtime (id,g,v)",
    );
    query(&session, mv_ddl);
    query(&session, &format!("INSERT INTO mv_runtime {definition}"));
    let mut view = (*f.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    // CREATE MATERIALIZED VIEW derives writable types from its defining SELECT.
    // Preserve that contract in this metadata fixture instead of inventing SUM precision.
    let select = astersql_parser::New()
        .ParseOneStmt(definition, "", "")
        .unwrap()
        .into_any()
        .downcast::<ast::SelectStmt>()
        .unwrap();
    let version = f
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    let source = session.compile_mview_source(*select, version).unwrap();
    assert_eq!(view.Columns.len(), source.Schema().len());
    for (column, output) in view.Columns.iter_mut().zip(source.Schema()) {
        column.FieldType = output.field_type.clone();
    }

    let mut base = (*f.domain.table_by_name("test", "src_runtime").unwrap()).clone();
    view.MaterializedView = Some(astersql_meta_model::MaterializedViewInfo {
        BaseTableIDs: vec![base.ID],
        SQLContent: definition.into(),
        DefinitionDivPrecisionIncrement: 9,
        DefinitionTimeZone: astersql_meta_model::TimeZoneLocation {
            name: "UTC".into(),
            ..Default::default()
        },
        ..Default::default()
    });
    base.MaterializedViewBase
        .as_mut()
        .unwrap()
        .MViewIDs
        .push(view.ID);
    let view_id = view.ID;
    let mut log = (*f
        .domain
        .info_schema()
        .TableByID(base.MaterializedViewBase.as_ref().unwrap().MLogID)
        .unwrap()
        .ModelMeta()
        .unwrap())
    .clone();
    log.MaterializedViewLog
        .as_mut()
        .unwrap()
        .DependentMViewIDs
        .push(view_id);
    let log_id = log.ID;
    save_meta(&f, log);
    save_meta(&f, view);
    save_meta(&f, base);
    let read = f
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    query(
        &session,
        &format!(
            "INSERT INTO mysql.tidb_mview_refresh_info (MVIEW_ID,LAST_SUCCESS_READ_TSO) VALUES ({view_id},{read})"
        ),
    );
    query(
        &session,
        &format!(
            "INSERT INTO mysql.tidb_mview_fast_refresh_source_info (MVIEW_ID,MLOG_ID) VALUES ({view_id},{log_id})"
        ),
    );
    (f, session)
}
#[derive(Default)]
struct Observer {
    started: Vec<String>,
    ended: Vec<String>,
    planned: Vec<String>,
    panic_at: Option<&'static str>,
}
impl StepObserver for Observer {
    fn on_step_start(&mut self, step: &ObserveStep, _: SystemTime) {
        self.started.push(step.name.into());
    }
    fn on_step_end(&mut self, step: &ObserveStep, _: SystemTime, _: Option<&str>) {
        self.ended.push(step.name.into());
        if self.panic_at == Some(step.name) {
            panic!("original refresh panic");
        }
    }
    fn on_step_plan_rows(&mut self, step: &ObserveStep, rows: Vec<Vec<String>>) {
        assert_eq!(self.started.last().map(String::as_str), Some(step.name));
        assert!(!self.ended.iter().any(|name| name == step.name));
        assert!(!rows.is_empty());
        self.planned.push(step.name.into());
    }
}
fn run(
    session: &ConcreteSession,
    mode: &str,
    observer: &mut dyn StepObserver,
) -> (RefreshMaterializedViewExec, SessionResult<()>) {
    let statement = astersql_parser::New()
        .ParseOneStmt(
            &format!("REFRESH MATERIALIZED VIEW test.mv_runtime {mode}"),
            "",
            "",
        )
        .unwrap();
    let statement = statement
        .as_any()
        .downcast_ref::<ast::RefreshMaterializedViewStmt>()
        .unwrap()
        .clone();
    let mut executor = RefreshMaterializedViewExec::new(session.clone(), statement, false);
    let result = executor.next(Some(&mut *observer));
    // Utility Next is idempotent, including after a failed attempt.
    executor.next(Some(&mut *observer)).unwrap();
    (executor, result)
}
#[test]
fn port_a87bf8db64_runtime_real_rows_history_rollback_and_retry() {
    for mode in [
        "fast",
        "complete in place",
        "complete delta apply",
        "complete out of place",
    ] {
        let (f, session) = fixture();
        if mode == "complete out of place" {
            EnableMockDDLForTest(&f.domain).unwrap();
        }
        let before = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        let old = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        )[0][0]
            .parse::<u64>()
            .unwrap();
        query(&session, "DELETE FROM src_runtime WHERE id=2");
        query(&session, "UPDATE src_runtime SET g=3,v=5 WHERE id=3");
        query(&session, "INSERT INTO src_runtime VALUES (4,4,7)");
        let mut observer = Observer::default();
        let (_, result) = run(&session, mode, &mut observer);
        result.unwrap_or_else(|error| panic!("{mode}: {error}"));
        if matches!(mode, "fast" | "complete delta apply") {
            assert_eq!(observer.planned.len(), 1);
        }
        let sink_result = (
            session.session_vars.StmtCtx.AffectedRows(),
            session.session_vars.StmtCtx.GetMessage(),
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            vec![
                vec!["1", "10", "1"],
                vec!["3", "5", "1"],
                vec!["4", "7", "1"]
            ],
            "{mode}; sink={sink_result:?}; initial watermark={old}; history={:?}",
            query(
                &session,
                "SELECT REFRESH_ROWS,REFRESH_READ_TSO FROM mysql.tidb_mview_refresh_hist"
            )
        );
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_STATUS,REFRESH_METHOD FROM mysql.tidb_mview_refresh_hist"
            ),
            vec![vec!["success".to_owned(), format!("{mode} manual")]]
        );
        let new = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        )[0][0]
            .parse::<u64>()
            .unwrap();
        assert!(new > old);
        assert_eq!(observer.started, observer.ended);
        assert!(observer.ended.contains(&"FINALIZE_HIST".into()));
        let after = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        assert_eq!(before == after, mode != "complete out of place");
        query(&session, "INSERT INTO src_runtime VALUES (5,8,9)");
        let point = if mode == "complete out of place" {
            "mockRefreshMaterializedViewOutOfPlaceBuildErrorAfterLoadShadow"
        } else {
            "mockRefreshMaterializedViewErrorAfterDataChanges"
        };
        let guard = astersql_testkit_testfailpoint::enable(
            &format!("github.com/pingcap/tidb/pkg/executor/{point}"),
            "return(\"runtime failure\")",
        );
        let (_, result) = run(&session, mode, &mut Observer::default());
        assert!(result.unwrap_err().to_string().contains("runtime failure"));
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            vec![
                vec!["1", "10", "1"],
                vec!["3", "5", "1"],
                vec!["4", "7", "1"]
            ]
        );
        assert_eq!(
            query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            vec![vec![new.to_string()]]
        );
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist ORDER BY REFRESH_JOB_ID"
            ),
            vec![vec!["success"], vec!["failed"]]
        );
        assert_eq!(
            query(
                &session,
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
            ),
            vec![vec!["0"]]
        );
        let lock_session = ConcreteSession::new(f.domain.clone());
        let lock_name = format!("mv_refresh_{}_{}", f.db, after);
        assert_eq!(
            query(&lock_session, &format!("SELECT GET_LOCK('{lock_name}',0)")),
            vec![vec!["1"]]
        );
        assert_eq!(
            query(
                &lock_session,
                &format!("SELECT RELEASE_LOCK('{lock_name}')")
            ),
            vec![vec!["1"]]
        );
        drop(guard);
        let (_, result) = run(&session, mode, &mut Observer::default());
        result.unwrap();
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g").len(),
            4
        );
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist ORDER BY REFRESH_JOB_ID"
            ),
            vec![vec!["success"], vec!["failed"], vec!["success"]]
        );
    }
}

#[test]
fn port_a87bf8db64_internal_collectors_preserve_nested_ownership() {
    use super::mview_refresh::InternalCollectorGuard;
    let (_, session) = fixture();
    assert!(session.internal_collectors.borrow().stats.is_none());
    let outer = InternalCollectorGuard::attach(&session);
    let stats = session.internal_collectors.borrow().stats.clone().unwrap();
    let indexes = session
        .internal_collectors
        .borrow()
        .indexes
        .clone()
        .unwrap();
    {
        let _inner = InternalCollectorGuard::attach(&session);
        assert!(Arc::ptr_eq(
            &stats,
            session.internal_collectors.borrow().stats.as_ref().unwrap()
        ));
        assert!(Arc::ptr_eq(
            &indexes,
            session
                .internal_collectors
                .borrow()
                .indexes
                .as_ref()
                .unwrap()
        ));
    }
    assert!(Arc::ptr_eq(
        &stats,
        session.internal_collectors.borrow().stats.as_ref().unwrap()
    ));
    let table = session
        .domain
        .table_by_name("test", "mv_runtime")
        .unwrap()
        .ID;
    indexes.update(
        table,
        1,
        astersql_statistics_handle_usage::IndexUsageSample {
            query_total: 1,
            row_access_total: 2,
            ..Default::default()
        },
    );
    drop(outer);
    assert!(session.internal_collectors.borrow().stats.is_none());
    assert!(session.internal_collectors.borrow().indexes.is_none());
    assert_eq!(
        session
            .domain
            .internal_index_usage()
            .sample(table, 1)
            .row_access_total,
        2
    );
}

#[test]
fn port_a87bf8db64_initialization_restores_definition_and_execution_vars() {
    let (_, caller) = fixture();
    query(&caller, "SET tidb_mview_maintain_mem_quota=4096");
    query(
        &caller,
        "SET tidb_mview_maintain_isolation_read_engines='tikv'",
    );
    query(&caller, "SET tidb_mview_maintain_import_threads=3");
    query(&caller, "SET tidb_mview_maintain_import_disk_quota='2GiB'");
    query(&caller, "SET tidb_track_aggregate_memory_usage=OFF");
    query(&caller, "SET tidb_enable_parallel_hashagg_spill=OFF");
    let internal = ConcreteSession::new(caller.domain.clone());
    query(&internal, "SET sql_mode='STRICT_TRANS_TABLES'");
    query(&internal, "SET time_zone='+00:00'");
    query(&internal, "SET div_precision_increment=4");
    let mut info = caller
        .domain
        .table_by_name("test", "mv_runtime")
        .unwrap()
        .MaterializedView
        .clone()
        .unwrap();
    info.DefinitionTimeZone = astersql_meta_model::TimeZoneLocation {
        offset: 30,
        ..Default::default()
    };
    let names = [
        "sql_mode",
        "time_zone",
        "div_precision_increment",
        "tidb_mview_enable",
        "tidb_mem_quota_query",
        "tidb_isolation_read_engines",
        "tidb_max_tiflash_threads",
        "tiflash_query_spill_ratio",
        "tiflash_fine_grained_shuffle_batch_size",
    ];
    let inspect = format!(
        "SELECT {}",
        names
            .iter()
            .map(|name| format!("@@session.{name}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let before = query(&internal, &inspect);
    {
        let _guard =
            super::mview_refresh::initialize_session(&internal, &info, &caller, false).unwrap();
        assert_eq!(
            internal
                .session_vars
                .GetSystemVar("div_precision_increment")
                .as_deref(),
            Some("9")
        );
        assert_eq!(internal.state.borrow().sql_mode, "");
        assert_eq!(
            internal.session_vars.GetSystemVar("time_zone").as_deref(),
            Some("+00:00:30")
        );
        for (name, expected) in [
            ("tidb_mem_quota_query", "4096"),
            ("tidb_isolation_read_engines", "tikv"),
            ("tidb_mview_maintain_import_threads", "3"),
            ("tidb_mview_maintain_import_disk_quota", "2GiB"),
            ("tidb_track_aggregate_memory_usage", "OFF"),
            ("tidb_enable_parallel_hashagg_spill", "OFF"),
        ] {
            assert_eq!(
                internal.session_vars.GetSystemVar(name).as_deref(),
                Some(expected),
                "{name}"
            );
        }
    }
    assert_eq!(query(&internal, &inspect), before);
    assert_eq!(internal.state.borrow().sql_mode, "STRICT_TRANS_TABLES");
}

#[test]
fn port_a87bf8db64_slow_overhead_logs_preserve_mode_fields() {
    use super::mview_refresh::RefreshTimings;
    let table = astersql_meta_model::TableInfo {
        ID: 17,
        Name: ast::NewCIStr("overhead_test"),
        ..Default::default()
    };
    for out_of_place in [false, true] {
        for success in [false, true] {
            for (total, execution, logged) in [
                (3, 1, false),
                (6, 2, false),
                (6, 1, true),
                (9, 2, true),
                (1, 9, false),
                (5, 0, true),
            ] {
                let timings = RefreshTimings {
                    total: Duration::from_secs(total),
                    execution: Duration::from_secs(execution),
                    out_of_place,
                    success,
                    ..Default::default()
                };
                let before = BgLogger().entries().len();
                timings.emit(&table, "test");
                let logs = BgLogger().entries();
                assert_eq!(logs.len() - before, usize::from(logged));
                if logged {
                    let log = logs.last().unwrap();
                    assert!(
                        log.fields
                            .contains(&LogField::Bool("success".into(), success))
                    );
                    assert!(log.fields.contains(&LogField::U64(
                        "overhead".into(),
                        total.saturating_sub(execution) * 1_000_000_000
                    )));
                    let keys = log
                        .fields
                        .iter()
                        .map(|field| match field {
                            LogField::U64(name, _) => name.as_str(),
                            _ => "",
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(keys.contains(&"loadShadow"), out_of_place);
                    assert_eq!(keys.contains(&"cutover"), out_of_place);
                    assert_eq!(keys.contains(&"lockRefreshInfoRow"), !out_of_place);
                    assert_eq!(keys.contains(&"transactionTotal"), !out_of_place);
                }
            }
        }
    }
}

#[test]
fn port_a87bf8db64_out_of_place_panic_cleanup_preserves_original_failure() {
    for (panic_step, cleanup_fails, fail_after_load, committed) in [
        (Some("OUT_OF_PLACE_CREATE_SHADOW"), false, false, false),
        (Some("OUT_OF_PLACE_LOAD_SHADOW"), false, false, false),
        (Some("OUT_OF_PLACE_LOAD_SHADOW"), true, false, false),
        (Some("OUT_OF_PLACE_CUTOVER"), false, false, true),
        (None, true, true, false),
        (None, false, false, true),
    ] {
        let (f, session) = fixture();
        EnableMockDDLForTest(&f.domain).unwrap();
        let before_id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        let before_rows = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        query(&session, "INSERT INTO src_runtime VALUES (4,1,5)");
        let cleanup = cleanup_fails.then(|| astersql_testkit_testfailpoint::enable("github.com/pingcap/tidb/pkg/executor/mockRefreshMaterializedViewShadowCleanupError","return(\"shadow cleanup failure\")"));
        let failure = fail_after_load.then(|| astersql_testkit_testfailpoint::enable("github.com/pingcap/tidb/pkg/executor/mockRefreshMaterializedViewOutOfPlaceBuildErrorAfterLoadShadow","return(\"runtime failure\")"));
        let log_start = BgLogger().entries().len();
        let (executor, result) = run(
            &session,
            "complete out of place",
            &mut Observer {
                panic_at: panic_step,
                ..Default::default()
            },
        );
        let result_text = result.as_ref().err().map(ToString::to_string);
        if panic_step.is_some() {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("original refresh panic"),
                "panic step={panic_step:?}; result={result_text:?}"
            );
        } else if fail_after_load {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("runtime failure"));
            assert!(error.contains("shadow cleanup failure"));
        } else {
            result.unwrap();
        }
        assert_eq!(
            before_id != f.domain.table_by_name("test", "mv_runtime").unwrap().ID,
            committed
        );
        let after_rows = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        if committed {
            assert_eq!(after_rows[0], vec!["1", "35", "3"]);
        } else {
            assert_eq!(before_rows, after_rows);
        }
        assert_eq!(executor.timings.cleanup_shadow > Duration::ZERO, !committed);
        assert!(executor.timings.create_shadow > Duration::ZERO);
        if panic_step != Some("OUT_OF_PLACE_CREATE_SHADOW") {
            assert!(executor.timings.execution > Duration::ZERO);
        }
        if committed {
            assert!(executor.timings.cutover > Duration::ZERO);
        }
        assert_eq!(executor.timings.transaction_total, Duration::ZERO);
        let logs = BgLogger().entries();
        let cleanup_logs = logs[log_start..]
            .iter()
            .filter(|log| {
                log.message
                    == "failed to cleanup shadow table after out-of-place complete refresh error"
            })
            .collect::<Vec<_>>();
        assert_eq!(
            cleanup_logs.len(),
            usize::from(cleanup_fails),
            "{cleanup_logs:?}; result={result_text:?}"
        );
        assert_eq!(
            query(
                &session,
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
            ),
            vec![vec![if cleanup_fails { "1" } else { "0" }]]
        );
        drop(failure);
        drop(cleanup);
        if cleanup_fails {
            let shadow = cleanup_logs[0]
                .fields
                .iter()
                .find_map(|field| match field {
                    LogField::String(name, value) if name == "shadowTable" => Some(value.clone()),
                    _ => None,
                })
                .unwrap();
            super::mview_refresh::drop_shadow_table(&session, "test", &shadow).unwrap();
        }
        assert_eq!(
            query(
                &session,
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
            ),
            vec![vec!["0"]]
        );
    }
}

#[test]
fn port_a87bf8db64_tikv_import_sql_omits_unconfigured_options() {
    use super::mview_refresh::build_shadow_sql;
    let table = astersql_meta_model::TableInfo {
        MaterializedView: Some(astersql_meta_model::MaterializedViewInfo {
            SQLContent: "SELECT g,SUM(v),COUNT(*) FROM test.src GROUP BY g".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        build_shadow_sql("test", "shadow", &table, "TiKV", 0, "").unwrap(),
        "IMPORT INTO `test`.`shadow` FROM (SELECT g,SUM(v),COUNT(*) FROM test.src GROUP BY g) WITH disable_precheck"
    );
    assert_eq!(
        build_shadow_sql("test", "shadow", &table, "TiKV", 4, "1GiB").unwrap(),
        "IMPORT INTO `test`.`shadow` FROM (SELECT g,SUM(v),COUNT(*) FROM test.src GROUP BY g) WITH disable_precheck, thread=4, disk_quota='1GiB'"
    );
    assert_eq!(
        build_shadow_sql("test", "shadow", &table, "tikv", 4, "1GiB").unwrap(),
        "INSERT INTO `test`.`shadow` SELECT g,SUM(v),COUNT(*) FROM test.src GROUP BY g"
    );
    assert!(build_shadow_sql("test", "shadow", &Default::default(), "TiKV", 0, "").is_err());
}

#[test]
fn port_a87bf8db64_source_accepts_fractional_definition_timezone() {
    let (_, session) = fixture();
    for (zone, seconds) in [("+05:30", 19800), ("-03:30", -12600), ("+14:00", 50400)] {
        query(&session, &format!("SET time_zone='{zone}'"));
        let node = astersql_parser::New()
            .ParseOneStmt("SELECT NOW(6)", "", "")
            .unwrap();
        let select = node.into_any().downcast::<ast::SelectStmt>().unwrap();
        let version = session
            .domain
            .storage()
            .with_storage(|store| store.CurrentVersion("global"))
            .unwrap()
            .Ver;
        let before = chrono::Utc::now().naive_utc() + chrono::Duration::seconds(seconds);
        let mut source = session.compile_mview_source(*select, version).unwrap();
        use astersql_executor::adapter::ExecExecutor;
        source.Open().unwrap();
        let mut chunk = source.NewChunk();
        source.Next(&mut chunk).unwrap();
        assert_eq!(chunk.NumRows(), 1);
        let datum = chunk.GetRow(0).GetDatum(0, &source.Schema()[0].field_type);
        let actual = parse_runtime_datetime(&datum.ToString().unwrap()).unwrap();
        let after = chrono::Utc::now().naive_utc() + chrono::Duration::seconds(seconds);
        assert!(
            actual >= before - chrono::Duration::milliseconds(1)
                && actual <= after + chrono::Duration::milliseconds(1),
            "zone={zone} actual={actual} before={before} after={after}"
        );
        source.Close().unwrap();
    }
}

#[test]
fn port_a87bf8db64_where_nullable_keys_and_minmax_match_full_query() {
    let definition = "SELECT g,SUM(v),COUNT(v),COUNT(*),MIN(v),MAX(v) FROM test.src_runtime WHERE v IS NULL OR v>2 GROUP BY g";
    for mode in [
        "fast",
        "complete delta apply",
        "complete in place",
        "complete out of place",
    ] {
        let (f, session) = fixture_definition(
            "CREATE TABLE src_runtime(id int primary key,g int,v int,KEY gv(g,v))",
            "(1,NULL,10),(2,NULL,20),(3,2,30),(4,2,NULL),(5,9,1),(6,2,40),(9,2,35)",
            "CREATE TABLE mv_runtime(g int,s decimal(65,0),cv bigint not null,cnt bigint not null,mn int,mx int)",
            definition,
        );
        if mode == "complete out of place" {
            EnableMockDDLForTest(&f.domain).unwrap();
        }
        query(&session, "DELETE FROM src_runtime WHERE id=3");
        query(&session, "UPDATE src_runtime SET v=5 WHERE id=6");
        query(&session, "UPDATE src_runtime SET v=1 WHERE id=2");
        query(
            &session,
            "INSERT INTO src_runtime VALUES (7,NULL,30),(8,9,3)",
        );
        let (_, result) = run(&session, mode, &mut Observer::default());
        result.unwrap_or_else(|error| panic!("{mode}: {error}"));
        if mode == "fast" {
            let base = f.domain.table_by_name("test", "src_runtime").unwrap();
            let index = base
                .Indices
                .iter()
                .find(|index| index.Name.L == "gv")
                .unwrap();
            assert!(
                f.domain
                    .internal_index_usage()
                    .sample(base.ID, index.ID)
                    .row_access_total
                    > 0,
                "bound MIN/MAX lookup must consume the real covering index"
            );
        }
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            query(&session, &format!("{definition} ORDER BY g")),
            "{mode}"
        );
    }
}

#[test]
fn port_a87bf8db64_bounded_fast_persists_target_and_rejects_older_watermark() {
    let (_fixture, session) = fixture();
    query(&session, "INSERT INTO src_runtime VALUES(4,3,7)");
    let target = session
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    query(&session, "INSERT INTO src_runtime VALUES(5,4,8)");
    let command = format!("fast AS OF TIMESTAMP {target}");
    let (_, result) = run(&session, &command, &mut Observer::default());
    result.unwrap();
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![
            vec!["1", "30", "2"],
            vec!["2", "30", "1"],
            vec!["3", "7", "1"]
        ]
    );
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![target.to_string()]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_READ_TSO FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec![target.to_string()]]
    );
    let (_, result) = run(&session, &command, &mut Observer::default());
    result.unwrap();
    // An empty interval consumes no logs, even with a stale registration.
    query(
        &session,
        "INSERT INTO mysql.tidb_mview_fast_refresh_source_info (MVIEW_ID,MLOG_ID) SELECT MVIEW_ID,0 FROM mysql.tidb_mview_refresh_info",
    );
    run(&session, &command, &mut Observer::default()).1.unwrap();
    assert_eq!(session.session_vars.StmtCtx.AffectedRows(), 0);
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![target.to_string()]]
    );
    query(
        &session,
        "DELETE FROM mysql.tidb_mview_fast_refresh_source_info WHERE MLOG_ID=0",
    );
    assert_eq!(
        query(
            &session,
            "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["1"]]
    );
    let (_, result) = run(
        &session,
        &format!("fast AS OF TIMESTAMP {}", target - 1),
        &mut Observer::default(),
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("older than LAST_SUCCESS_READ_TSO")
    );
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![target.to_string()]]
    );
    let (_, result) = run(&session, "fast", &mut Observer::default());
    result.unwrap();
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g").len(),
        4
    );
}

#[test]
fn port_a87bf8db64_collectors_respect_stats_and_execution_info_switches() {
    use super::mview_refresh::InternalCollectorGuard;
    let (_, session) = fixture();
    session.domain.set_stats_updating(false);
    {
        let _guard = InternalCollectorGuard::attach(&session);
        assert!(session.internal_collectors.borrow().stats.is_none());
        assert!(session.internal_collectors.borrow().indexes.is_none());
    }
    session.domain.set_stats_updating(true);
    struct Restore(Arc<astersql_config::Config>, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            self.0.instance.enable_collect_execution_info.store(self.1);
        }
    }
    let config = astersql_config::get_global_config();
    let old = config.instance.enable_collect_execution_info.load();
    config.instance.enable_collect_execution_info.store(false);
    let _restore = Restore(config, old);
    {
        let _guard = InternalCollectorGuard::attach(&session);
        assert!(session.internal_collectors.borrow().stats.is_some());
        assert!(session.internal_collectors.borrow().indexes.is_none());
    }
    query(&session, "INSERT INTO src_runtime VALUES (4,3,7)");
    run(&session, "fast", &mut Observer::default()).1.unwrap();
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_ROWS FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["<nil>"]]
    );
}

#[test]
fn port_a87bf8db64_tikv_shadow_import_uses_autocommit_and_real_read_tso() {
    let (f, session) = fixture();
    query(
        &session,
        "CREATE TABLE shadow_import(g int not null,s decimal(65,0) not null,cnt bigint not null)",
    );
    let view = (*f.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    let mut shadow = (*f.domain.table_by_name("test", "shadow_import").unwrap()).clone();
    shadow.MaterializedViewShadow = Some(astersql_meta_model::MaterializedViewShadowInfo {
        SourceMViewID: view.ID,
    });
    save_meta(&f, shadow);
    session.state.borrow_mut().in_restricted_sql = true;
    let sql = super::mview_refresh::build_shadow_sql("test", "shadow_import", &view, "TiKV", 0, "")
        .unwrap();
    assert!(session.state.borrow().transaction.is_none());
    query(&session, &sql);
    assert!(session.state.borrow().transaction.is_none());
    let info: serde_json::Value =
        serde_json::from_str(&session.state.borrow().last_query_info).unwrap();
    assert!(info["start_ts"].as_u64().is_some_and(|ts| ts > 0), "{info}");
    assert_eq!(
        query(&session, "SELECT * FROM shadow_import ORDER BY g"),
        query(&session, "SELECT * FROM mv_runtime ORDER BY g")
    );
}

#[test]
fn port_a87bf8db64_manual_cancel_rolls_back_and_records_requester() {
    use astersql_testkit_testfailpoint as fp;
    struct CancelObserver {
        session: ConcreteSession,
        watched: Arc<AtomicBool>,
        requester: Option<&'static str>,
        requested: bool,
    }
    impl StepObserver for CancelObserver {
        fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
        fn on_step_end(&mut self, step: &ObserveStep, _: SystemTime, error: Option<&str>) {
            if self.requested
                || error.is_some()
                || !matches!(
                    step.name,
                    "DATA_CHANGE_FAST_MERGE"
                        | "DATA_CHANGE_COMPLETE_INSERT"
                        | "DATA_CHANGE_COMPLETE_DELTA_APPLY"
                        | "OUT_OF_PLACE_LOAD_SHADOW"
                )
            {
                return;
            }
            self.requested = true;
            let job=query(&self.session,"SELECT REFRESH_JOB_ID FROM mysql.tidb_mview_refresh_hist WHERE REFRESH_STATUS='running'")[0][0].clone();
            if let Some(requester) = self.requester {
                assert_eq!(requester, "'operator'@'localhost'");
                let mut caller = ConcreteSession::new(self.session.domain.clone());
                caller.login_user = Some("operator".into());
                caller.login_host = Some("localhost".into());
                caller.authenticated_host = Some("localhost".into());
                query(
                    &caller,
                    &format!("CANCEL MATERIALIZED VIEW REFRESH JOB {job}"),
                );
            } else {
                query(
                    &self.session,
                    &format!("CANCEL MATERIALIZED VIEW REFRESH JOB {job}"),
                );
            }
            let until = Instant::now() + Duration::from_secs(5);
            while !self.watched.load(Ordering::Acquire) && Instant::now() < until {
                std::thread::park_timeout(Duration::from_millis(1));
            }
            assert!(
                self.watched.load(Ordering::Acquire),
                "real cancellation watcher did not observe committed request"
            );
        }
    }
    for (mode, requester) in [
        ("fast", None),
        ("complete in place", None),
        ("complete delta apply", None),
        ("complete out of place", Some("'operator'@'localhost'")),
    ] {
        let (f, session) = fixture();
        if mode == "complete out of place" {
            EnableMockDDLForTest(&f.domain).unwrap();
        }
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        let watermark = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        );
        query(&session, "INSERT INTO src_runtime VALUES(4,3,7)");
        let watched = Arc::new(AtomicBool::new(false));
        let callback = watched.clone();
        let _callback = fp::enable_concurrent_call(
            "github.com/pingcap/tidb/pkg/executor/mvTaskCancelWatcherRequested",
            move || {
                callback.store(true, Ordering::Release);
            },
        );
        let _poll = fp::enable(
            "github.com/pingcap/tidb/pkg/executor/mockMVTaskMonitorPollInterval",
            "return(1)",
        );
        let _heartbeat = fp::enable(
            "github.com/pingcap/tidb/pkg/executor/mockMVTaskHistHeartbeatInterval",
            "return(1)",
        );
        if requester.is_some() {
            query(&session, "CREATE USER 'operator'@'localhost'");
            query(
                &session,
                "GRANT OPERATE VIEW ON test.mv_runtime TO 'operator'@'localhost'",
            );
        }
        let mut observer = CancelObserver {
            session: session.clone(),
            watched,
            requester,
            requested: false,
        };
        let (_, result) = run(&session, mode, &mut observer);
        assert_eq!(
            result.unwrap_err().to_string(),
            "materialized view task canceled manually"
        );
        assert!(observer.requested);
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            before
        );
        assert_eq!(
            query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            watermark
        );
        let reason = requester.map_or_else(
            || "cancelled manually".to_owned(),
            |user| format!("cancelled manually by {user}"),
        );
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_STATUS,REFRESH_FAILED_REASON FROM mysql.tidb_mview_refresh_hist"
            ),
            vec![vec!["failed".to_owned(), reason]]
        );
        let job = query(
            &session,
            "SELECT REFRESH_JOB_ID FROM mysql.tidb_mview_refresh_hist",
        )[0][0]
            .clone();
        assert!(
            session
                .execute(&format!("CANCEL MATERIALIZED VIEW REFRESH JOB {job}"))
                .is_err()
        );
        run(&session, mode, &mut Observer::default()).1.unwrap();
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g").len(),
            3
        );
    }
}

#[test]
fn port_a87bf8db64_source_preserves_current_mv_column_types() {
    let (f, session) = fixture();
    query(&session, "INSERT INTO src_runtime VALUES(4,1,7)");
    let table = f.domain.table_by_name("test", "mv_runtime").unwrap();
    let version = f
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    for sql in ["SELECT mv.g,mv.s,mv.cnt FROM test.mv_runtime AS mv"] {
        let node = astersql_parser::New()
            .ParseOneStmt(sql, "", "")
            .unwrap()
            .into_any()
            .downcast::<ast::SelectStmt>()
            .unwrap();
        let executor = session.compile_mview_source(*node, version).unwrap();
        for (i, col) in executor.Schema().iter().enumerate() {
            assert!(
                col.field_type.Equal(&table.Columns[i].FieldType),
                "simple current column {i}: source={:?} target={:?}; plan={:?}",
                col.field_type,
                table.Columns[i].FieldType,
                session.mview_plan_rows.borrow()
            );
        }
    }
    let (definition, select, _) =
        super::mview_source::definition(&session, "test", &table).unwrap();
    let log = f
        .domain
        .info_schema()
        .TableByID(definition.mlog_table_id)
        .unwrap()
        .ModelMeta()
        .unwrap();
    assert!(
        !query(&session, &format!("SELECT * FROM test.`{}`", log.Name.O)).is_empty(),
        "real MLog is empty after base INSERT"
    );
    for sql in [format!("SELECT _tidb_commit_ts FROM test.`{}`", log.Name.O)] {
        let select = astersql_parser::New()
            .ParseOneStmt(&sql, "", "")
            .unwrap()
            .into_any()
            .downcast::<ast::SelectStmt>()
            .unwrap();
        let mut scan = session.compile_mview_source(*select, version).unwrap();
        scan.Open().unwrap();
        let mut chunk = scan.NewChunk();
        scan.Next(&mut chunk).unwrap();
        assert!(chunk.NumRows() > 0, "real MLog typed scan empty");
        let value = chunk
            .GetRow(0)
            .GetDatum(0, &scan.Schema()[0].field_type)
            .GetUint64();
        assert!(
            value > 1_000_000_000,
            "commit timestamp projection read {value} instead of actual MVCC version"
        );
        let watermark = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        )[0][0]
            .parse::<u64>()
            .unwrap();
        assert!(
            value > watermark,
            "ML actual commit tso {value} is not newer than initial watermark {watermark}"
        );
        scan.Close().unwrap();
        let sql = format!(
            "SELECT _tidb_commit_ts FROM test.`{}` WHERE _tidb_commit_ts > {watermark}",
            log.Name.O
        );
        let select = astersql_parser::New()
            .ParseOneStmt(&sql, "", "")
            .unwrap()
            .into_any()
            .downcast::<ast::SelectStmt>()
            .unwrap();
        let mut bounded = session.compile_mview_source(*select, version).unwrap();
        bounded.Open().unwrap();
        let mut data = bounded.NewChunk();
        bounded.Next(&mut data).unwrap();
        assert!(
            data.NumRows() > 0,
            "real ts predicate removed new log rows, ts={value}, watermark={watermark}, pk={}, plan={:?}",
            log.PKIsHandle,
            session.mview_plan_rows.borrow()
        );
        bounded.Close().unwrap();
    }
    let (source, plan) = astersql_planner_core::mview_refresh_source::BuildFastRefreshSource(
        &definition,
        "mv_runtime",
        &log.Name.O,
        &select,
        astersql_planner_core::MViewBuildOptions {
            from_ts: query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
            )[0][0]
                .parse()
                .unwrap(),
            to_ts: 0,
        },
    )
    .unwrap();
    let mut executor = session.compile_mview_source(source, version).unwrap();
    for i in 0..table.Columns.len() {
        let source = &executor.Schema()[plan.delta_column_count + i].field_type;
        assert!(
            source.Equal(&table.Columns[i].FieldType),
            "merge current column {i}: source={source:?} target={:?}; plan={:?}",
            table.Columns[i].FieldType,
            session.mview_plan_rows.borrow()
        );
    }
    use astersql_executor::adapter::ExecExecutor;
    executor.Open().unwrap();
    let mut chunk = executor.NewChunk();
    executor
        .NextWithContext(
            &astersql_executor::adapter::ExecutionContext {
                sql_killer: Some(session.sql_killer.clone()),
                ..Default::default()
            },
            &mut chunk,
        )
        .unwrap();
    assert!(
        chunk.NumRows() > 0,
        "real signed delta aggregation produced no rows; plans={:?}",
        session.mview_plan_rows.borrow()
    );
    let values = chunk
        .GetRow(0)
        .GetDatumRow(
            &executor
                .Schema()
                .iter()
                .map(|column| column.field_type.clone())
                .collect::<Vec<_>>(),
        )
        .iter()
        .map(|datum| datum.ToString().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        &values[..5],
        &["1", "7", "1", "30", "2"],
        "actual merge source row {values:?}"
    );
    executor.Close().unwrap();
}

#[test]
fn port_a87bf8db64_history_fallback_and_purge_hazard_preserve_watermark() {
    for before_history in [true, false] {
        let (_, session) = fixture();
        let watermark = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        );
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        query(&session, "INSERT INTO src_runtime VALUES (4,3,7)");
        let fault = before_history.then(|| astersql_testkit_testfailpoint::enable(
            "github.com/pingcap/tidb/pkg/executor/mockRefreshMaterializedViewErrorBeforeInsertHist",
            "return(\"before running history\")",
        ));
        if !before_history {
            let table = session.domain.table_by_name("test", "src_runtime").unwrap();
            let log = table.MaterializedViewBase.as_ref().unwrap().MLogID;
            let last = watermark[0][0].parse::<u64>().unwrap();
            query(
                &session,
                &format!(
                    "UPDATE mysql.tidb_mlog_purge_info SET LAST_PURGED_TSO={} WHERE MLOG_ID={log}",
                    last + 1
                ),
            );
        }
        let mut observer = Observer::default();
        let (_, result) = run(&session, "fast", &mut observer);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(if before_history {
                "before running history"
            } else {
                "may have been purged"
            }),
            "{error}"
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            before
        );
        assert_eq!(
            query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            watermark
        );
        let history = query(
            &session,
            "SELECT REFRESH_STATUS,REFRESH_READ_TSO,REFRESH_FAILED_REASON FROM mysql.tidb_mview_refresh_hist",
        );
        assert_eq!(history.len(), 1);
        assert_eq!(history[0][0], "failed");
        assert_eq!(history[0][1], "<nil>");
        assert!(history[0][2].contains(if before_history {
            "before running history"
        } else {
            "may have been purged"
        }));
        if !before_history {
            assert_eq!(
                observer.ended.last().map(String::as_str),
                Some("FINALIZE_HIST")
            );
        }
        drop(fault);
    }
}

#[test]
fn port_a87bf8db64_refresh_info_nowait_preserves_locked_row_and_failure_timing() {
    let (_, session) = fixture();
    let locker = ConcreteSession::new(session.domain.clone());
    query(&locker, "BEGIN PESSIMISTIC");
    let watermark = query(
        &locker,
        "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info FOR UPDATE",
    );
    let (executor, result) = run(&session, "fast", &mut Observer::default());
    let error = result
        .expect_err("refresh must not bypass the locked watermark row")
        .to_string();
    assert!(
        error.contains("NOWAIT") && error.contains("3572"),
        "{error}"
    );
    assert!(executor.timings.lock_refresh_info > Duration::ZERO);
    assert!(executor.timings.transaction_total > Duration::ZERO);
    query(&locker, "ROLLBACK");
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        watermark
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["failed"]]
    );
    let (_, result) = run(&session, "fast", &mut Observer::default());
    result.unwrap();
}

#[test]
fn port_05fd982b2d_sql_entry_executes_real_refresh() {
    let (_f, session) = fixture();
    query(&session, "INSERT INTO src_runtime VALUES (4,1,40)");
    query(
        &session,
        "REFRESH MATERIALIZED VIEW test.mv_runtime complete in place",
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![vec!["1", "70", "3"], vec!["2", "30", "1"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["success"]]
    );
}

#[test]
fn port_05fd982b2d_dry_run_profile_and_plain_preserve_entry_contract() {
    for (mode, step, operator) in [
        ("fast", "DATA_CHANGE_FAST_MERGE", "MViewDeltaMerge"),
        ("complete in place", "DATA_CHANGE_COMPLETE_INSERT", "Insert"),
        (
            "complete delta apply",
            "DATA_CHANGE_COMPLETE_DELTA_APPLY",
            "MViewCompleteDeltaApply",
        ),
        (
            "complete out of place",
            "OUT_OF_PLACE_LOAD_SHADOW",
            "Insert",
        ),
    ] {
        let (f, session) = fixture();
        if mode == "complete out of place" {
            EnableMockDDLForTest(&f.domain).unwrap();
        }
        let old_id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        query(&session, "INSERT INTO src_runtime VALUES(4,1,40)");
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        let watermark = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        );
        let refresh = format!("REFRESH MATERIALIZED VIEW test.mv_runtime {mode}");
        for _ in 0..2 {
            let plan = format!("{:?}", query(&session, &format!("{refresh} DRY RUN")));
            assert!(plan.contains(step), "{mode}: {plan}");
            assert!(plan.contains(operator), "{mode}: {plan}");
            assert!(plan.contains("FINALIZE_HIST"));
            assert!(!plan.contains("status:success"));
            assert_eq!(
                query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
                before
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
                ),
                watermark
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist"
                ),
                vec![vec!["0"]]
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
                ),
                vec![vec!["0"]]
            );
        }
        let profile = format!("{:?}", query(&session, &format!("{refresh} WITH PROFILE")));
        assert!(profile.contains(step));
        assert!(profile.contains(operator), "{mode}: {profile}");
        assert!(profile.contains("status:success, time:"));
        assert!(profile.contains("actRows:"), "{mode}: {profile}");
        assert!(profile.contains("loops:"), "{mode}: {profile}");
        assert!(profile.contains("FINALIZE_HIST"));
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            vec![vec!["1", "70", "3"], vec!["2", "30", "1"]]
        );
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_STATUS,REFRESH_METHOD FROM mysql.tidb_mview_refresh_hist"
            ),
            vec![vec!["success".to_string(), format!("{mode} manual")]]
        );
        let current_id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        assert_eq!(old_id == current_id, mode != "complete out of place");
        query(&session, "INSERT INTO src_runtime VALUES(5,3,50)");
        query(&session, &refresh);
        assert!(session.protocol_state().affected_rows > 0);
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            vec![
                vec!["1", "70", "3"],
                vec!["2", "30", "1"],
                vec!["3", "50", "1"]
            ]
        );
        assert!(format!("{:?}", query(&session, &format!("{refresh} DRY RUN"))).contains(step));
        assert!(!session.state.borrow().in_restricted_sql);
    }
}

#[test]
fn port_05fd982b2d_transaction_direct_prepared_and_autocommit_validation() {
    let (_f, session) = fixture();
    let refresh = "REFRESH MATERIALIZED VIEW test.mv_runtime complete in place";
    assert!(
        session
            .execute("REFRESH MATERIALIZED VIEW test.mv_runtime WITH ASYNC MODE complete in place")
            .err()
            .unwrap()
            .to_string()
            .contains("WITH ASYNC MODE is not supported yet")
    );
    for suffix in ["", " DRY RUN", " WITH PROFILE"] {
        query(&session, "BEGIN");
        assert!(
            session
                .execute(&format!("{refresh}{suffix}"))
                .err()
                .unwrap()
                .to_string()
                .contains("cannot run REFRESH MATERIALIZED VIEW in explicit transaction")
        );
        query(&session, "ROLLBACK");
    }
    query(&session, &format!("PREPARE refresh_stmt FROM '{refresh}'"));
    query(&session, "BEGIN");
    assert!(
        session
            .execute("EXECUTE refresh_stmt")
            .err()
            .unwrap()
            .to_string()
            .contains("cannot run REFRESH MATERIALIZED VIEW in explicit transaction")
    );
    query(&session, "ROLLBACK");
    query(&session, "DEALLOCATE PREPARE refresh_stmt");
    query(&session, "SET autocommit=0");
    query(&session, refresh);
    query(&session, "INSERT INTO src_runtime VALUES(4,1,40)");
    assert!(
        session
            .execute(refresh)
            .err()
            .unwrap()
            .to_string()
            .contains("cannot run REFRESH MATERIALIZED VIEW in explicit transaction")
    );
    query(&session, "ROLLBACK");
    query(&session, "SET autocommit=1");
}

#[test]
fn port_05fd982b2d_entry_privileges_and_cancel_request() {
    let (f, session) = fixture();
    query(&session, "CREATE USER 'refresh_entry_u'@'%'");
    let mut user = ConcreteSession::new(f.domain.clone());
    user.login_user = Some("refresh_entry_u".into());
    user.login_host = Some("%".into());
    user.authenticated_host = Some("%".into());
    let refresh = "REFRESH MATERIALIZED VIEW test.mv_runtime complete delta apply";
    assert!(
        user.execute(refresh)
            .err()
            .unwrap()
            .to_string()
            .contains("OPERATE VIEW command denied")
    );
    query(
        &session,
        "GRANT OPERATE VIEW ON test.mv_runtime TO 'refresh_entry_u'@'%'",
    );
    assert!(
        user.execute(refresh)
            .err()
            .unwrap()
            .to_string()
            .contains("SELECT command denied")
    );
    for suffix in [" DRY RUN", " WITH PROFILE"] {
        assert!(
            user.execute(&format!("{refresh}{suffix}"))
                .err()
                .unwrap()
                .to_string()
                .contains("SHOW VIEW command denied")
        );
    }
    query(
        &session,
        "GRANT SHOW VIEW ON test.mv_runtime TO 'refresh_entry_u'@'%'",
    );
    for suffix in [" DRY RUN", " WITH PROFILE"] {
        assert!(
            user.execute(&format!("{refresh}{suffix}"))
                .err()
                .unwrap()
                .to_string()
                .contains("SELECT command denied")
        );
    }
    query(
        &session,
        "GRANT SELECT ON test.src_runtime TO 'refresh_entry_u'@'%'",
    );
    query(&user, refresh);
    for suffix in [" DRY RUN", " WITH PROFILE"] {
        assert!(
            format!("{:?}", query(&user, &format!("{refresh}{suffix}"))).contains("FINALIZE_HIST")
        );
    }
    let id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    query(
        &session,
        &format!(
            "INSERT INTO mysql.tidb_mview_refresh_hist (REFRESH_JOB_ID,MVIEW_ID,REFRESH_METHOD,REFRESH_STATUS) VALUES(9000000000000000001,{id},'fast manual','running'),(9000000000000000002,{id},'fast manual','success')"
        ),
    );
    query(
        &session,
        "REVOKE OPERATE VIEW ON test.mv_runtime FROM 'refresh_entry_u'@'%'",
    );
    assert!(
        user.execute("CANCEL MATERIALIZED VIEW REFRESH JOB 9000000000000000001")
            .err()
            .unwrap()
            .to_string()
            .contains("OPERATE VIEW command denied")
    );
    query(
        &session,
        "GRANT OPERATE VIEW ON test.mv_runtime TO 'refresh_entry_u'@'%'",
    );
    query(
        &user,
        "CANCEL MATERIALIZED VIEW REFRESH JOB 9000000000000000001",
    );
    assert_eq!(
        query(
            &session,
            "SELECT CANCEL_REQUEST_TIME IS NOT NULL,CANCEL_REQUESTED_BY FROM mysql.tidb_mview_refresh_hist WHERE REFRESH_JOB_ID=9000000000000000001"
        ),
        vec![vec!["1", "'refresh_entry_u'@'%'"]]
    );
    for id in [
        9000000000000000001_i64,
        9000000000000000002,
        9000000000000000003,
    ] {
        assert!(
            user.execute(&format!("CANCEL MATERIALIZED VIEW REFRESH JOB {id}"))
                .err()
                .unwrap()
                .to_string()
                .contains(&format!("cannot cancel materialized view refresh job {id}"))
        );
    }
    query(
        &session,
        "INSERT INTO mysql.tidb_mview_refresh_hist (REFRESH_JOB_ID,MVIEW_ID,REFRESH_METHOD,REFRESH_STATUS) VALUES(9000000000000000004,-1234,'fast manual','running')",
    );
    assert_eq!(
        user.execute("CANCEL MATERIALIZED VIEW REFRESH JOB 9000000000000000004")
            .err()
            .unwrap()
            .to_string(),
        "refresh materialized view: cannot resolve target materialized view -1234 for cancel job 9000000000000000004"
    );
    query(&session, "DROP TABLE mysql.tidb_mview_refresh_hist");
    assert_eq!(
        user.execute("CANCEL MATERIALIZED VIEW REFRESH JOB 9000000000000000001")
            .err()
            .unwrap()
            .to_string(),
        "refresh materialized view: required system table mysql.tidb_mview_refresh_hist does not exist"
    );
}

#[test]
fn port_05fd982b2d_purge_next_null_logs_only_automatic_and_redacts_literals() {
    let message = "purge materialized view log: automatic purge schedule disabled because NEXT expression evaluated to NULL, updating NEXT_PURGE_UNIX_SECONDS to NULL";
    for (expression, want_null, want_log) in [
        ("", true, false),
        ("DATE_ADD(NOW(), INTERVAL 1 HOUR)", false, false),
        (
            "CAST(NULLIF('purge-next-secret','purge-next-secret') AS DATETIME)",
            true,
            true,
        ),
    ] {
        let (f, session) = fixture();
        let base = f.domain.table_by_name("test", "src_runtime").unwrap();
        let mut log = (*f
            .domain
            .info_schema()
            .TableByID(base.MaterializedViewBase.as_ref().unwrap().MLogID)
            .unwrap()
            .ModelMeta()
            .unwrap())
        .clone();
        log.MaterializedViewLog.as_mut().unwrap().PurgeNext = expression.into();
        save_meta(&f, log);
        let before = BgLogger().entries().len();
        query(&session, "PURGE MATERIALIZED VIEW LOG ON test.src_runtime");
        assert!(
            !BgLogger().entries()[before..]
                .iter()
                .any(|e| e.message == message)
        );
        let before = BgLogger().entries().len();
        let old_restricted = session.state.borrow().in_restricted_sql;
        session.state.borrow_mut().in_restricted_sql = true;
        query(&session, "PURGE MATERIALIZED VIEW LOG ON test.src_runtime");
        session.state.borrow_mut().in_restricted_sql = old_restricted;
        assert_eq!(
            query(
                &session,
                "SELECT NEXT_PURGE_UNIX_SECONDS IS NULL FROM mysql.tidb_mlog_purge_info"
            ),
            vec![vec![if want_null { "1" } else { "0" }]]
        );
        let logs = BgLogger().entries();
        let logs = logs[before..]
            .iter()
            .filter(|e| e.message == message)
            .collect::<Vec<_>>();
        assert_eq!(!logs.is_empty(), want_log);
        for log in logs {
            assert!(
                log.fields
                    .contains(&LogField::String("schemaName".into(), "test".into()))
            );
            assert!(log.fields.contains(&LogField::String(
                "tableName".into(),
                "$mlog$src_runtime".into()
            )));
            assert!(!format!("{:?}", log.fields).contains("purge-next-secret"));
        }
    }
}

#[test]
fn port_05fd982b2d_profile_requires_actual_operator_rows() {
    for mode in ["fast", "complete delta apply"] {
        let (_f, session) = fixture();
        for values in ["(4,1,40)", "(5,3,50),(6,3,60)"] {
            let before = query(&session, "SELECT COUNT(*) FROM test.src_runtime")[0][0]
                .parse::<u64>()
                .unwrap();
            query(
                &session,
                &format!("INSERT INTO src_runtime VALUES {values}"),
            );
            let after = query(&session, "SELECT COUNT(*) FROM test.src_runtime")[0][0]
                .parse::<u64>()
                .unwrap();
            let source_table = if mode == "fast" {
                "$mlog$src_runtime"
            } else {
                "src_runtime"
            };
            // FAST reads the newly committed insert batch after its persisted
            // watermark; COMPLETE reads the full base relation. Query actual
            // base cardinalities rather than estimates or hidden commit-TS SQL.
            let expected = if mode == "fast" {
                after - before
            } else {
                after
            }
            .to_string();
            let output = query(
                &session,
                &format!("REFRESH MATERIALIZED VIEW test.mv_runtime {mode} WITH PROFILE"),
            );
            let scan = output
                .iter()
                .map(|row| &row[0])
                .find(|line| {
                    line.contains("TableScan") && line.contains(&format!("table:{source_table}"))
                })
                .unwrap_or_else(|| panic!("actual MLog scan absent: {output:?}"));
            let measured = scan
                .split("actRows:")
                .nth(1)
                .and_then(|field| field.split(" | ").next())
                .expect("Go Analyze=true profile must include actual operator row statistics");
            assert_eq!(measured, expected, "{scan}");
            assert!(scan.contains("loops:"), "{scan}");
            assert!(scan.contains("open:"), "{scan}");
            assert!(scan.contains("close:"), "{scan}");
            assert!(
                output
                    .iter()
                    .any(|row| row[0].contains("MView") && row[0].contains("actRows:0")),
                "write sink returns no result rows: {output:?}"
            );
        }
    }
}

#[test]
fn port_63ec01b244_empty_mlog_optimized_plan_and_real_refresh() {
    for (predicate, empty) in [
        ("false", true),
        ("g = 1 and g = 2", true),
        ("g > 1 and g < 0", false),
        ("g is null and g is not null", false),
    ] {
        // Only CREATE MV setup is metadata-based. Every source is optimized and
        // executed by the real planner and KV runtime; refresh owns real transactions.
        let definition = format!(
            "SELECT g,COUNT(1),MAX(v),MIN(v),SUM(v) FROM test.src_runtime WHERE {predicate} GROUP BY g"
        );
        let (f, session) = fixture_definition(
            "CREATE TABLE src_runtime (id int primary key,g int,v int not null,key idx_g(g))",
            "(1,1,10),(2,1,20)",
            "CREATE TABLE mv_runtime (g int,cnt bigint not null,mx int,mn int,s decimal(65,0))",
            &definition,
        );
        query(&session, "INSERT INTO src_runtime VALUES (3,1,30)");
        let table = f.domain.table_by_name("test", "mv_runtime").unwrap();
        let (def, select, _) = super::mview_source::definition(&session, "test", &table).unwrap();
        let log = f
            .domain
            .info_schema()
            .TableByID(def.mlog_table_id)
            .unwrap()
            .ModelMeta()
            .unwrap();
        let (source, mut plan) =
            astersql_planner_core::mview_refresh_source::BuildFastRefreshSource(
                &def,
                "mv_runtime",
                &log.Name.O,
                &select,
                astersql_planner_core::MViewBuildOptions {
                    from_ts: 0,
                    to_ts: 0,
                },
            )
            .unwrap();
        let ts = f
            .domain
            .storage()
            .with_storage(|store| store.CurrentVersion("global"))
            .unwrap()
            .Ver;
        let _child = session
            .compile_mview_source_with_empty(source, ts, None, Some(&mut plan))
            .unwrap();
        assert_eq!(plan.mlog_empty, empty, "{predicate}");
        assert_eq!(
            plan.full_update_inner_source.is_none(),
            empty,
            "{predicate}"
        );
        assert_eq!(
            plan.full_update_index_ranges.is_empty(),
            empty,
            "{predicate}"
        );
        let dry = query(
            &session,
            "REFRESH MATERIALIZED VIEW mv_runtime FAST DRY RUN",
        );
        assert!(
            dry.iter().any(|r| r[0].contains("DATA_CHANGE_FAST_MERGE")),
            "{dry:?}"
        );
        assert_eq!(
            query(
                &session,
                "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist"
            ),
            vec![vec!["0"]]
        );
        for suffix in ["", " WITH PROFILE"] {
            let observed = query(
                &session,
                &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST{suffix}"),
            );
            if !suffix.is_empty() {
                assert!(
                    observed
                        .iter()
                        .any(|r| r[0].contains("DATA_CHANGE_FAST_MERGE")),
                    "{observed:?}"
                );
                assert!(
                    observed
                        .iter()
                        .any(|r| r[0].contains("MViewDeltaMerge") && r[0].contains("actRows:0")),
                    "{observed:?}"
                );
            }
            assert_eq!(session.session_vars.StmtCtx.AffectedRows(), 0);
            assert_eq!(
                session.session_vars.StmtCtx.GetMessage(),
                "Rows inserted: 0  Updated: 0  Deleted: 0"
            );
            assert!(query(&session, "SELECT * FROM mv_runtime").is_empty());
        }
        assert_eq!(
            query(
                &session,
                "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist WHERE REFRESH_STATUS='success' AND REFRESH_COMMIT_TSO>REFRESH_READ_TSO"
            ),
            vec![vec!["2"]]
        );
    }
}

#[test]
fn port_63ec01b244_shadow_import_empty_select_retains_actual_snapshot() {
    let (f, session) = fixture();
    query(
        &session,
        "CREATE TABLE shadow_import(g int not null,s decimal(65,0) not null,cnt bigint not null)",
    );
    let mut view = (*f.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    view.MaterializedView.as_mut().unwrap().SQLContent =
        "SELECT g,SUM(v),COUNT(*) FROM test.src_runtime WHERE FALSE GROUP BY g".into();
    let mut shadow = (*f.domain.table_by_name("test", "shadow_import").unwrap()).clone();
    shadow.MaterializedViewShadow = Some(astersql_meta_model::MaterializedViewShadowInfo {
        SourceMViewID: view.ID,
    });
    save_meta(&f, shadow);
    session.state.borrow_mut().in_restricted_sql = true;
    let ts = f
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    let sql =
        super::mview_refresh::build_shadow_sql("test", "shadow_import", &view, "TiKV", 12, "64gib")
            .unwrap();
    assert!(sql.contains("thread=12"), "{sql}");
    assert!(sql.contains("64gib"), "{sql}");
    for pinned in [None, Some(ts)] {
        session.state.borrow_mut().snapshot_read_ts = pinned;
        query(&session, &sql);
        assert_eq!(session.protocol_state().affected_rows, 0);
        let info: serde_json::Value =
            serde_json::from_str(&session.state.borrow().last_query_info).unwrap();
        let read = info["start_ts"]
            .as_u64()
            .expect("empty SELECT still records its read TSO");
        assert!(read > 0, "{info}");
        if let Some(ts) = pinned {
            assert_eq!(read, ts, "{info}");
        }
        assert_eq!(session.state.borrow().snapshot_read_ts, pinned);
        assert!(session.state.borrow().transaction.is_none());
        assert!(query(&session, "SELECT * FROM shadow_import").is_empty());
    }
    assert!(
        super::mview_refresh::build_shadow_sql("test", "shadow_import", &view, "tidb", 12, "64gib")
            .unwrap()
            .starts_with("INSERT INTO")
    );
}

#[test]
fn port_63ec01b244_real_cutover_publishes_complete_event_once() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    let old = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    query(&session, "INSERT INTO src_runtime VALUES (4,4,40)");
    run(&session, "complete out of place", &mut Observer::default())
        .1
        .unwrap();
    let new = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    assert_ne!(new, old);
    let events = query(
        &session,
        "SELECT schema_change FROM mysql.tidb_ddl_notifier",
    );
    let cutovers = events
        .iter()
        .map(|row| serde_json::from_str::<serde_json::Value>(&row[0]).unwrap())
        .filter(|event| {
            event["type"].as_u64()
                == Some(
                    astersql_meta_model::group_3::ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER as u64,
                )
        })
        .collect::<Vec<_>>();
    assert_eq!(cutovers.len(), 1);
    let new_info: astersql_meta_model::TableInfo =
        serde_json::from_value(cutovers[0]["table_info"].clone()).unwrap();
    let old_info: astersql_meta_model::TableInfo =
        serde_json::from_value(cutovers[0]["old_table_info"].clone()).unwrap();
    assert_eq!((new_info.ID, old_info.ID), (new, old));
    assert_eq!(
        (new_info.Name.L.as_str(), old_info.Name.L.as_str()),
        ("mv_runtime", "mv_runtime")
    );
}

#[test]
fn port_63ec01b244_statement_result_all_refresh_modes() {
    // TestMaterializedViewRefreshStatementResult: each mode reports the writes
    // it actually performs, including bounded FAST and shadow-table loading.
    for (mode, inserted, updated, deleted) in [
        ("fast", 1, 1, 1),
        ("bounded fast", 1, 1, 1),
        ("complete delta apply", 1, 1, 1),
        ("complete in place", 2, 0, 2),
        ("complete out of place", 2, 0, 0),
    ] {
        let (f, session) = fixture_definition(
            "CREATE TABLE src_runtime (id int primary key,g int not null,v int not null)",
            "(1,1,10),(2,2,20)",
            "CREATE TABLE mv_runtime (g int not null,s decimal(65,0) not null,cnt bigint not null)",
            "SELECT g,SUM(v),COUNT(1) FROM test.src_runtime GROUP BY g",
        );
        EnableMockDDLForTest(&f.domain).unwrap();
        query(&session, "CREATE INDEX idx_result_g ON mv_runtime(g)");
        assert!(session.last_execute_ddl(), "{mode}");
        query(&session, "UPDATE src_runtime SET v=11 WHERE id=1");
        query(&session, "DELETE FROM src_runtime WHERE id=2");
        query(&session, "INSERT INTO src_runtime VALUES (3,3,30)");
        let command = if mode == "bounded fast" {
            let target = f
                .domain
                .storage()
                .with_storage(|store| store.CurrentVersion("global"))
                .unwrap()
                .Ver;
            format!("fast AS OF TIMESTAMP {target}")
        } else {
            mode.to_owned()
        };
        query(
            &session,
            &format!("REFRESH MATERIALIZED VIEW mv_runtime {command}"),
        );
        assert!(!session.last_execute_ddl(), "{mode}");
        assert_eq!(
            session.session_vars.StmtCtx.AffectedRows(),
            inserted + updated + deleted,
            "{mode}"
        );
        assert_eq!(
            session.session_vars.StmtCtx.GetMessage(),
            format!("Rows inserted: {inserted}  Updated: {updated}  Deleted: {deleted}"),
            "{mode}"
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            vec![vec!["1", "11", "1"], vec!["3", "30", "1"]],
            "{mode}"
        );
    }
}

#[test]
fn port_63ec01b244_bounded_minmax_uses_target_data_snapshot() {
    // The deleted maximum requires a lookup. A later insert must not leak into
    // that lookup at the earlier target (Go's MinMaxTargetSnapshot/data case).
    let (f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int primary key,g int not null,v int not null,key idx_g(g))",
        "(1,1,10),(2,1,20),(3,1,30)",
        "CREATE TABLE mv_runtime (g int not null,cnt bigint not null,mx int,mn int)",
        "SELECT g,COUNT(1),MAX(v),MIN(v) FROM test.src_runtime GROUP BY g",
    );
    query(&session, "DELETE FROM src_runtime WHERE id=3");
    let target = f
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    query(&session, "INSERT INTO src_runtime VALUES (4,1,100)");
    query(
        &session,
        &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {target}"),
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime"),
        vec![vec!["1", "2", "20", "10"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![target.to_string()]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_READ_TSO,REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec![target.to_string(), "success".into()]]
    );
    // Equal target is a no-op, with a zero statement result and no extra history.
    query(
        &session,
        &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {target}"),
    );
    assert_eq!(session.session_vars.StmtCtx.AffectedRows(), 0);
    assert_eq!(
        session.session_vars.StmtCtx.GetMessage(),
        "Rows inserted: 0  Updated: 0  Deleted: 0"
    );
    assert_eq!(
        query(
            &session,
            "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["1"]]
    );
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime"),
        vec![vec!["1", "3", "100", "10"]]
    );
}

#[test]
fn port_63ec01b244_refresh_info_and_rows_share_commit_snapshot() {
    // requireRefreshInfoSnapshotMatchesLatestSuccessHist checks durable state
    // at commit TSO, while the defining query must match at refresh read TSO.
    for mode in [
        "fast",
        "bounded fast",
        "complete delta apply",
        "complete in place",
    ] {
        let (f, session) = fixture();
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        let command = if mode == "bounded fast" {
            let target = f
                .domain
                .storage()
                .with_storage(|store| store.CurrentVersion("global"))
                .unwrap()
                .Ver;
            format!("fast AS OF TIMESTAMP {target}")
        } else {
            mode.to_owned()
        };
        query(
            &session,
            &format!("REFRESH MATERIALIZED VIEW mv_runtime {command}"),
        );
        let history = query(
            &session,
            "SELECT REFRESH_READ_TSO,REFRESH_COMMIT_TSO FROM mysql.tidb_mview_refresh_hist WHERE REFRESH_STATUS='success'",
        );
        assert_eq!(history.len(), 1, "{mode}");
        let read = history[0][0].parse::<u64>().unwrap();
        let commit = history[0][1].parse::<u64>().unwrap();
        assert!(commit > read && read > 0, "{mode}: {history:?}");
        let refreshed = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        // A later refresh and base write must not rewrite either historical view.
        query(&session, "INSERT INTO src_runtime VALUES (5,4,50)");
        query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
        let reader = ConcreteSession::new(f.domain.clone());
        query(&reader, "USE test");
        reader.state.borrow_mut().snapshot_read_ts = Some(commit);
        assert_eq!(
            query(
                &reader,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            vec![vec![read.to_string()]],
            "{mode}"
        );
        assert_eq!(
            query(&reader, "SELECT * FROM mv_runtime ORDER BY g"),
            refreshed,
            "{mode}"
        );
        reader.state.borrow_mut().snapshot_read_ts = Some(read);
        assert_eq!(
            query(
                &reader,
                "SELECT g,SUM(v),COUNT(1) FROM src_runtime GROUP BY g ORDER BY g"
            ),
            refreshed,
            "{mode}"
        );
        reader.state.borrow_mut().snapshot_read_ts = None;
    }
}

#[test]
fn port_63ec01b244_manual_and_automatic_scheduling() {
    for mode in ["fast", "complete delta apply", "complete out of place"] {
        for (start, next) in [
            (
                "DATE_ADD(NOW(), INTERVAL 2 HOUR)",
                "DATE_ADD(NOW(), INTERVAL 40 MINUTE)",
            ),
            ("DATE_ADD(NOW(), INTERVAL 2 HOUR)", ""),
            ("", ""),
        ] {
            let (f, session) = fixture();
            if mode == "complete out of place" {
                EnableMockDDLForTest(&f.domain).unwrap();
            }
            let mut table = (*f.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
            let info = table.MaterializedView.as_mut().unwrap();
            info.RefreshStartWith = start.into();
            info.RefreshNext = next.into();
            save_meta(&f, table);
            let sentinel = chrono::Utc::now().timestamp() + 10800;
            query(
                &session,
                &format!(
                    "UPDATE mysql.tidb_mview_refresh_info SET NEXT_REFRESH_UNIX_SECONDS={sentinel},LAST_SUCCESS_REFRESH_END_UNIX_SECONDS={}",
                    chrono::Utc::now().timestamp() - 120
                ),
            );
            query(
                &session,
                &format!("REFRESH MATERIALIZED VIEW mv_runtime {mode}"),
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT NEXT_REFRESH_UNIX_SECONDS FROM mysql.tidb_mview_refresh_info"
                ),
                vec![vec![sentinel.to_string()]],
                "manual {mode}"
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT REFRESH_METHOD,REFRESH_SCHEDULE_DURATION_SEC IS NULL FROM mysql.tidb_mview_refresh_hist ORDER BY REFRESH_JOB_ID DESC LIMIT 1"
                ),
                vec![vec![format!("{mode} manual"), "1".into()]]
            );
            query(
                &session,
                &format!(
                    "UPDATE mysql.tidb_mview_refresh_info SET LAST_SUCCESS_REFRESH_END_UNIX_SECONDS={}",
                    chrono::Utc::now().timestamp() - 120
                ),
            );
            query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
            let metric = astersql_metrics::MVServiceRefreshScheduleDurationHistogram();
            let count = metric.get_sample_count();
            session.state.borrow_mut().in_restricted_sql = true;
            query(
                &session,
                &format!("REFRESH MATERIALIZED VIEW mv_runtime {mode}"),
            );
            session.state.borrow_mut().in_restricted_sql = false;
            let schedule = query(
                &session,
                "SELECT NEXT_REFRESH_UNIX_SECONDS FROM mysql.tidb_mview_refresh_info",
            );
            if next.is_empty() {
                assert_eq!(schedule, vec![vec!["<nil>"]], "{mode}/{start}");
            } else {
                let seconds =
                    schedule[0][0].parse::<i64>().unwrap() - chrono::Utc::now().timestamp();
                assert!((1200..7200).contains(&seconds), "{mode}: {seconds}");
            }
            assert_eq!(
                query(
                    &session,
                    "SELECT REFRESH_METHOD,REFRESH_SCHEDULE_DURATION_SEC >= 100,REFRESH_SCHEDULE_DURATION_SEC <= 150 FROM mysql.tidb_mview_refresh_hist ORDER BY REFRESH_JOB_ID DESC LIMIT 1"
                ),
                vec![vec![format!("{mode} auto"), "1".into(), "1".into()]]
            );
            assert!(metric.get_sample_count() > count);
            query(
                &session,
                "UPDATE mysql.tidb_mview_refresh_info SET LAST_SUCCESS_REFRESH_END_UNIX_SECONDS=NULL",
            );
            session.state.borrow_mut().in_restricted_sql = true;
            query(
                &session,
                &format!("REFRESH MATERIALIZED VIEW mv_runtime {mode}"),
            );
            session.state.borrow_mut().in_restricted_sql = false;
            assert_eq!(
                query(
                    &session,
                    "SELECT REFRESH_SCHEDULE_DURATION_SEC IS NOT NULL,REFRESH_SCHEDULE_DURATION_SEC >= 0 FROM mysql.tidb_mview_refresh_hist ORDER BY REFRESH_JOB_ID DESC LIMIT 1"
                ),
                vec![vec!["1", "1"]]
            );
        }
    }
}

#[test]
fn port_63ec01b244_failed_alert_survives_history_failures() {
    for (early, history_failure) in [(false, false), (true, true), (false, true)] {
        let (f, session) = fixture();
        let mut table = (*f.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
        table.MaterializedView.as_mut().unwrap().AlertRefreshFailed = true;
        save_meta(&f, table);
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        let watermark = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        );
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        let failure = astersql_testkit_testfailpoint::enable(
            &format!(
                "github.com/pingcap/tidb/pkg/executor/{}",
                if early {
                    "mockRefreshMaterializedViewErrorBeforeInsertHist"
                } else {
                    "mockRefreshMaterializedViewErrorAfterDataChanges"
                }
            ),
            "return(\"refresh data failure\")",
        );
        let history = history_failure.then(|| {
            astersql_testkit_testfailpoint::enable(
                &format!(
                    "github.com/pingcap/tidb/pkg/executor/{}",
                    if early {
                        "mockInsertRefreshHistFailedError"
                    } else {
                        "mockFinalizeRefreshHistError"
                    }
                ),
                "return(true)",
            )
        });
        let error = run(&session, "complete delta apply", &mut Observer::default())
            .1
            .unwrap_err()
            .to_string();
        assert!(error.contains("refresh data failure"), "{error}");
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_FAILED,ALERT_LEVEL IS NULL FROM mysql.tidb_mview_refresh_alert"
            ),
            vec![vec!["YES", "1"]]
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            before
        );
        assert_eq!(
            query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            watermark
        );
        let hist = query(
            &session,
            "SELECT REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist",
        );
        if early {
            assert!(hist.is_empty(), "{hist:?}");
        } else {
            assert_eq!(
                hist,
                vec![vec![if history_failure { "running" } else { "failed" }]]
            );
        }
        drop(history);
        drop(failure);
        query(
            &session,
            "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE DELTA APPLY",
        );
        assert!(query(&session, "SELECT * FROM mysql.tidb_mview_refresh_alert").is_empty());
    }
}

#[test]
fn port_63ec01b244_missing_refresh_info_and_constraint_check_modes() {
    for mode in ["complete in place", "complete delta apply"] {
        let (_, session) = fixture();
        query(
            &session,
            "SET tidb_constraint_check_in_place_pessimistic=OFF",
        );
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        query(
            &session,
            &format!("REFRESH MATERIALIZED VIEW mv_runtime {mode}"),
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            query(
                &session,
                "SELECT g,SUM(v),COUNT(1) FROM src_runtime GROUP BY g ORDER BY g"
            )
        );
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        query(&session, "DELETE FROM mysql.tidb_mview_refresh_info");
        let error = run(&session, mode, &mut Observer::default())
            .1
            .unwrap_err()
            .to_string();
        assert!(error.contains("refresh info row missing"), "{error}");
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            before
        );
        assert_eq!(
            query(
                &session,
                "SELECT REFRESH_STATUS,REFRESH_READ_TSO IS NULL,REFRESH_FAILED_REASON IS NOT NULL FROM mysql.tidb_mview_refresh_hist ORDER BY REFRESH_JOB_ID DESC LIMIT 1"
            ),
            vec![vec!["failed", "1", "1"]]
        );
    }
}

#[test]
fn port_63ec01b244_cutover_dependency_and_cas_contracts() {
    struct Intervene {
        session: ConcreteSession,
        action: &'static str,
        hit: bool,
    }
    impl StepObserver for Intervene {
        fn on_step_start(&mut self, step: &ObserveStep, _: SystemTime) {
            if step.name == "OUT_OF_PLACE_CUTOVER" && !self.hit {
                self.hit = true;
                match self.action {
                    "missing" => {
                        query(
                            &self.session,
                            "DELETE FROM mysql.tidb_mview_fast_refresh_source_info",
                        );
                    }
                    "watermark" => {
                        query(
                            &self.session,
                            "UPDATE mysql.tidb_mview_refresh_info SET LAST_SUCCESS_READ_TSO=LAST_SUCCESS_READ_TSO+1",
                        );
                    }
                    "revision" => {
                        query(&self.session, "CREATE INDEX mv_s ON mv_runtime(s)");
                    }
                    _ => {}
                }
            }
        }
        fn on_step_end(&mut self, _: &ObserveStep, _: SystemTime, _: Option<&str>) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
    }
    for action in ["success", "watermark", "revision", "missing"] {
        let (f, session) = fixture();
        EnableMockDDLForTest(&f.domain).unwrap();
        let old = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        let mut observer = Intervene {
            session: session.clone(),
            action,
            hit: false,
        };
        let result = run(&session, "complete out of place", &mut observer).1;
        assert!(observer.hit);
        let new = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        let base = f.domain.table_by_name("test", "src_runtime").unwrap();
        let base_info = base.MaterializedViewBase.as_ref().unwrap();
        let schema = f.domain.info_schema();
        let log = schema
            .TableByID(base_info.MLogID)
            .unwrap()
            .ModelMeta()
            .unwrap();
        let ids = &log.MaterializedViewLog.as_ref().unwrap().DependentMViewIDs;
        if action == "success" {
            result.unwrap();
            assert_ne!(new, old);
            assert!(base_info.MViewIDs.contains(&new) && !base_info.MViewIDs.contains(&old));
            assert!(ids.contains(&new) && !ids.contains(&old));
            assert_eq!(
                query(
                    &session,
                    "SELECT MVIEW_ID,MLOG_ID FROM mysql.tidb_mview_fast_refresh_source_info"
                ),
                vec![vec![new.to_string(), base_info.MLogID.to_string()]]
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_info"
                ),
                vec![vec![new.to_string()]]
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT REFRESH_COMMIT_TSO IS NULL,REFRESH_READ_TSO>0 FROM mysql.tidb_mview_refresh_hist"
                ),
                vec![vec!["1", "1"]]
            );
        } else {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains(if action == "missing" {
                    "input log records are missing"
                } else if action == "watermark" {
                    "stale LAST_SUCCESS_READ_TSO"
                } else {
                    "stale old materialized view revision"
                }),
                "{error}"
            );
            assert_eq!(new, old);
            assert_eq!(ids, &[old]);
            assert_eq!(
                query(
                    &session,
                    "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_info"
                ),
                vec![vec![old.to_string()]]
            );
            assert_eq!(
                query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
                before
            );
            assert_eq!(
                query(
                    &session,
                    "SELECT REFRESH_STATUS,REFRESH_READ_TSO IS NULL FROM mysql.tidb_mview_refresh_hist"
                ),
                vec![vec!["failed", "1"]]
            );
        }
        assert_eq!(
            query(
                &session,
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
            ),
            vec![vec!["0"]]
        );
    }
}

#[test]
fn port_63ec01b244_index_ddl_keeps_materialized_view_columns_writable() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    let columns = f
        .domain
        .table_by_name("test", "mv_runtime")
        .unwrap()
        .Columns
        .len();
    query(&session, "CREATE INDEX idx_g ON mv_runtime(g)");
    query(&session, "DROP INDEX idx_g ON mv_runtime");
    for sql in [
        "CREATE INDEX idx_expr ON mv_runtime ((g+1))",
        "ALTER TABLE mv_runtime ADD INDEX idx_expr2 ((g+1))",
    ] {
        let error = session
            .execute(sql)
            .err()
            .expect("expression index must be rejected")
            .to_string();
        assert!(error.contains("materialized view"), "{sql}: {error}");
        assert_eq!(
            f.domain
                .table_by_name("test", "mv_runtime")
                .unwrap()
                .Columns
                .len(),
            columns
        );
    }
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    query(
        &session,
        "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE DELTA APPLY",
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        query(
            &session,
            "SELECT g,SUM(v),COUNT(1) FROM src_runtime GROUP BY g ORDER BY g"
        )
    );
}

#[test]
fn port_63ec01b244_bounded_minmax_with_index_schema_changes() {
    let (f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int primary key,g int not null,v int not null,key idx_gv(g,v))",
        "(1,1,10),(2,1,20),(3,1,30)",
        "CREATE TABLE mv_runtime (g int not null,cnt bigint not null,mx int,mn int)",
        "SELECT g,COUNT(1),MAX(v),MIN(v) FROM test.src_runtime GROUP BY g",
    );
    EnableMockDDLForTest(&f.domain).unwrap();
    query(&session, "DELETE FROM src_runtime WHERE id=3");
    let target = f
        .domain
        .storage()
        .with_storage(|s| s.CurrentVersion("global"))
        .unwrap()
        .Ver;
    query(&session, "CREATE INDEX idx_g ON src_runtime(g)");
    query(
        &session,
        "ALTER TABLE src_runtime ALTER INDEX idx_gv INVISIBLE",
    );
    query(
        &session,
        &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {target}"),
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime"),
        vec![vec!["1", "2", "20", "10"]]
    );
    query(&session, "DELETE FROM src_runtime WHERE id=2");
    let target = f
        .domain
        .storage()
        .with_storage(|s| s.CurrentVersion("global"))
        .unwrap()
        .Ver;
    query(
        &session,
        &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {target}"),
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime"),
        vec![vec!["1", "1", "10", "10"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![target.to_string()]]
    );
}

#[test]
fn port_63ec01b244_dry_run_window_and_purge_guards() {
    let (f, session) = fixture();
    let before = query(&session, "select * from mv_runtime order by g");
    let last = query(
        &session,
        "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
    )[0][0]
        .parse::<u64>()
        .unwrap();
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    let target = f
        .domain
        .storage()
        .with_storage(|s| s.CurrentVersion("global"))
        .unwrap()
        .Ver;
    for suffix in ["".to_owned(), format!(" AS OF TIMESTAMP {target}")] {
        let rows = query(
            &session,
            &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST{suffix} DRY RUN"),
        );
        let text = format!("{rows:?}");
        assert!(text.contains("[S04 DATA_CHANGE_FAST_MERGE]"), "{text}");
        assert!(text.contains("MViewDeltaMerge"), "{text}");
        assert!(text.contains("_tidb_commit_ts"), "{text}");
        assert!(text.contains(&last.to_string()), "{text}");
        if !suffix.is_empty() {
            assert!(text.contains(&target.to_string()), "{text}");
        }
    }
    let error = session
        .execute(&format!(
            "REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {} DRY RUN",
            last - 1
        ))
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("older than LAST_SUCCESS_READ_TSO"),
        "{error}"
    );
    query(
        &session,
        &format!(
            "UPDATE mysql.tidb_mlog_purge_info SET LAST_PURGED_TSO={}",
            last + 1
        ),
    );
    let error = session
        .execute("REFRESH MATERIALIZED VIEW mv_runtime FAST DRY RUN")
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("may have been purged"), "{error}");
    let text = format!(
        "{:?}",
        query(
            &session,
            &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {last} DRY RUN")
        )
    );
    assert!(text.contains("[S04 DATA_CHANGE_FAST_MERGE]"));
    assert!(!text.contains("MViewDeltaMerge"), "{text}");
    query(
        &session,
        &format!("REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {last}"),
    );
    assert_eq!(session.session_vars.StmtCtx.AffectedRows(), 0);
    assert_eq!(
        query(
            &session,
            "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["0"]]
    );
    assert_eq!(
        query(&session, "select * from mv_runtime order by g"),
        before
    );
    assert_eq!(
        query(
            &session,
            "select LAST_SUCCESS_READ_TSO from mysql.tidb_mview_refresh_info"
        ),
        vec![vec![last.to_string()]]
    );
    let err = session
        .execute("refresh materialized view mv_runtime fast")
        .err()
        .unwrap();
    assert!(
        err.to_string()
            .contains("materialized view log may have been purged beyond LAST_SUCCESS_READ_TSO")
    );
}

#[test]
fn port_63ec01b244_history_lifecycle_heartbeat_retry_and_monitor_stop() {
    struct Inspect {
        session: ConcreteSession,
        inspected: bool,
    }
    impl StepObserver for Inspect {
        fn on_step_start(&mut self, step: &ObserveStep, _: SystemTime) {
            if step.name != "DATA_CHANGE_COMPLETE_DELTA_APPLY" {
                return;
            }
            assert_eq!(
                query(
                    &self.session,
                    "SELECT REFRESH_STATUS,REFRESH_END_TIME IS NULL,REFRESH_READ_TSO IS NULL,REFRESH_FAILED_REASON IS NULL,LAST_HEARTBEAT_TIME IS NOT NULL FROM mysql.tidb_mview_refresh_hist"
                ),
                vec![vec!["running", "1", "1", "1", "1"]]
            );
            let first = query(
                &self.session,
                "SELECT LAST_HEARTBEAT_TIME FROM mysql.tidb_mview_refresh_hist",
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if query(
                    &self.session,
                    "SELECT LAST_HEARTBEAT_TIME FROM mysql.tidb_mview_refresh_hist",
                ) != first
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "heartbeat must update while the real refresh is paused"
                );
                std::thread::park_timeout(Duration::from_millis(5));
            }
            self.inspected = true;
        }
        fn on_step_end(&mut self, _: &ObserveStep, _: SystemTime, _: Option<&str>) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
    }
    let (_, session) = fixture();
    let _poll = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/executor/mockMVTaskMonitorPollInterval",
        "return(5)",
    );
    let _heartbeat = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/executor/mockMVTaskHistHeartbeatInterval",
        "return(5)",
    );
    let polls = Arc::new(AtomicU64::new(0));
    let count = polls.clone();
    let _observe = astersql_testkit_testfailpoint::enable_concurrent_call(
        "github.com/pingcap/tidb/pkg/executor/mvTaskMonitorPolled",
        move || {
            count.fetch_add(1, Ordering::SeqCst);
        },
    );
    let _retry = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/executor/mockFinalizeRefreshHistError",
        "1*return(true)",
    );
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    let mut observer = Inspect {
        session: session.clone(),
        inspected: false,
    };
    run(&session, "complete delta apply", &mut observer)
        .1
        .unwrap();
    assert!(observer.inspected);
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_STATUS,REFRESH_END_TIME IS NOT NULL,REFRESH_READ_TSO>0,REFRESH_FAILED_REASON IS NULL,LAST_HEARTBEAT_TIME IS NOT NULL FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["success", "1", "1", "1", "1"]]
    );
    let finished = polls.load(Ordering::SeqCst);
    assert!(finished > 0);
    std::thread::park_timeout(Duration::from_millis(30));
    assert_eq!(
        polls.load(Ordering::SeqCst),
        finished,
        "joined monitor must not keep polling after refresh"
    );
}

#[test]
fn port_63ec01b244_fast_refresh_updates_persisted_stats_modify_count() {
    let (f, session) = fixture();
    let id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    f.domain.dump_stats_delta_to_kv(true).unwrap();
    query(&session, "ANALYZE TABLE mv_runtime");
    assert_eq!(
        query(
            &session,
            &format!("SELECT modify_count,count FROM mysql.stats_meta WHERE table_id={id}")
        ),
        vec![vec!["0", "2"]]
    );
    query(&session, "DELETE FROM src_runtime WHERE id=1");
    query(&session, "DELETE FROM src_runtime WHERE id=3");
    query(&session, "INSERT INTO src_runtime VALUES (4,3,4)");
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![vec!["1", "20", "1"], vec!["3", "4", "1"]]
    );
    f.domain.dump_stats_delta_to_kv(true).unwrap();
    assert_eq!(
        query(
            &session,
            &format!("SELECT modify_count,count FROM mysql.stats_meta WHERE table_id={id}")
        ),
        vec![vec!["3", "2"]]
    );
}

#[test]
fn port_63ec01b244_out_of_place_preserves_previous_commit_snapshot() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    let old_id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    let hist = query(
        &session,
        "SELECT REFRESH_READ_TSO,REFRESH_COMMIT_TSO FROM mysql.tidb_mview_refresh_hist",
    );
    let read = hist[0][0].clone();
    let commit = hist[0][1].parse::<u64>().unwrap();
    let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
    query(&session, "INSERT INTO src_runtime VALUES (5,4,50)");
    query(
        &session,
        "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE OUT OF PLACE",
    );
    let new_id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    assert_ne!(new_id, old_id);
    let reader = ConcreteSession::new(f.domain.clone());
    query(&reader, "USE test");
    query(&reader, &format!("SET tidb_snapshot='{commit}'"));
    assert_eq!(
        query(
            &reader,
            "SELECT MVIEW_ID,LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![old_id.to_string(), read]]
    );
    assert_eq!(
        query(&reader, "SELECT * FROM mv_runtime ORDER BY g"),
        before
    );
    query(&reader, "SET tidb_snapshot=''");
}

#[test]
fn port_63ec01b244_bounded_gc_safe_point_only_guards_minmax_lookup() {
    for minmax in [false, true] {
        for dry in [false, true] {
            let definition = if minmax {
                "SELECT g,COUNT(1),MAX(v),MIN(v) FROM test.src_runtime GROUP BY g"
            } else {
                "SELECT g,SUM(v),COUNT(1) FROM test.src_runtime GROUP BY g"
            };
            let ddl = if minmax {
                "CREATE TABLE mv_runtime(g int not null,cnt bigint not null,mx int,mn int)"
            } else {
                "CREATE TABLE mv_runtime(g int not null,s decimal(65,0),cnt bigint not null)"
            };
            let (f, session) = fixture_definition(
                "CREATE TABLE src_runtime(id int primary key,g int not null,v int not null,key idx_g(g))",
                "(1,1,10)",
                ddl,
                definition,
            );
            let watermark = query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
            );
            query(&session, "INSERT INTO src_runtime VALUES (2,1,20)");
            let target = f
                .domain
                .storage()
                .with_storage(|s| s.CurrentVersion("global"))
                .unwrap()
                .Ver;
            let safe = chrono::DateTime::from_timestamp_millis((target >> 18) as i64 + 1000)
                .unwrap()
                .format("%Y%m%d-%H:%M:%S %z")
                .to_string();
            query(
                &session,
                &format!(
                    "INSERT INTO mysql.tidb(variable_name,variable_value,comment) VALUES ('tikv_gc_safe_point','{safe}','safe point regression') ON DUPLICATE KEY UPDATE variable_value=VALUES(variable_value)"
                ),
            );
            let sql = format!(
                "REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP {target}{}",
                if dry { " DRY RUN" } else { "" }
            );
            if minmax {
                let error = session
                    .execute(&sql)
                    .err()
                    .expect("MIN/MAX target older than GC safe point must fail")
                    .to_string();
                assert!(
                    error.to_ascii_lowercase().contains("snapshot")
                        && error.to_ascii_lowercase().contains("old"),
                    "{error}"
                );
                assert_eq!(
                    query(
                        &session,
                        "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
                    ),
                    watermark
                );
                assert_eq!(
                    query(&session, "SELECT * FROM mv_runtime"),
                    vec![vec!["1", "1", "10", "10"]]
                );
                if !dry {
                    assert_eq!(
                        query(
                            &session,
                            "SELECT REFRESH_STATUS,REFRESH_READ_TSO,REFRESH_FAILED_REASON IS NOT NULL FROM mysql.tidb_mview_refresh_hist"
                        ),
                        vec![vec!["failed".into(), target.to_string(), "1".into()]]
                    );
                }
            } else {
                query(&session, &sql);
                if !dry {
                    assert_eq!(
                        query(&session, "SELECT * FROM mv_runtime"),
                        vec![vec!["1", "30", "2"]]
                    );
                    assert_eq!(
                        query(
                            &session,
                            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
                        ),
                        vec![vec![target.to_string()]]
                    );
                }
            }
            if dry {
                assert!(query(&session, "SELECT * FROM mysql.tidb_mview_refresh_hist").is_empty());
            }
        }
    }
}

#[test]
fn port_63ec01b244_unsigned_build_read_tso_survives_real_cutover() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    let old = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    let tso = (1_u64 << 63) + 12345;
    let _override = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/ddl/mockMViewRefreshOutOfPlacePersistReadTSO",
        &format!("return(\"{tso}\")"),
    );
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    query(
        &session,
        "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE OUT OF PLACE",
    );
    let new = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    assert_ne!(new, old);
    assert_eq!(
        query(
            &session,
            "SELECT MVIEW_ID,LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![new.to_string(), tso.to_string()]]
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![
            vec!["1", "30", "2"],
            vec!["2", "30", "1"],
            vec!["3", "40", "1"]
        ]
    );
}

#[test]
fn port_63ec01b244_shadow_is_protected_during_real_refresh() {
    struct Probe {
        session: ConcreteSession,
        hit: bool,
    }
    impl StepObserver for Probe {
        fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
        fn on_step_end(&mut self, step: &ObserveStep, _: SystemTime, error: Option<&str>) {
            if step.name != "OUT_OF_PLACE_CREATE_SHADOW" || error.is_some() {
                return;
            }
            let shadows = query(
                &self.session,
                "SELECT table_name FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'",
            );
            assert_eq!(shadows.len(), 1);
            let name = &shadows[0][0];
            let error = self
                .session
                .execute(&format!("CREATE MATERIALIZED VIEW LOG ON `{name}` (g)"))
                .err()
                .unwrap()
                .to_string();
            assert!(error.to_ascii_lowercase().contains("base table"), "{error}");
            let mut caller = ConcreteSession::new(self.session.domain.clone());
            query(&caller, "USE test");
            caller.login_user = Some("shadow_probe".into());
            caller.login_host = Some("%".into());
            caller.authenticated_host = Some("%".into());
            for (sql, expected) in [
                (
                    format!("INSERT INTO `{name}` VALUES(9,9,9)"),
                    "not updatable",
                ),
                (
                    format!("ALTER TABLE `{name}` ADD COLUMN x INT"),
                    "materialized view shadow table",
                ),
                (
                    format!("DROP TABLE `{name}`"),
                    "materialized view shadow table",
                ),
                (
                    format!("UPDATE src_runtime n JOIN `{name}` s ON n.g=s.g SET n.v=s.s"),
                    "SELECT command denied",
                ),
                (
                    format!("DELETE n FROM src_runtime n JOIN `{name}` s ON n.g=s.g"),
                    "SELECT command denied",
                ),
            ] {
                let error = caller
                    .execute(&sql)
                    .err()
                    .expect("shadow operation must fail")
                    .to_string();
                assert!(error.contains(expected), "{sql}: {error}");
            }
            self.hit = true;
        }
    }
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    let mut probe = Probe {
        session: session.clone(),
        hit: false,
    };
    run(&session, "complete out of place", &mut probe)
        .1
        .unwrap();
    assert!(probe.hit);
    assert_eq!(
        query(
            &session,
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
        ),
        vec![vec!["0"]]
    );
}

#[test]
fn port_63ec01b244_complete_refresh_uses_locking_read_after_concurrent_preupdate() {
    struct Preupdate {
        caller: ConcreteSession,
        watermark: bool,
        hit: bool,
    }
    impl StepObserver for Preupdate {
        fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
        fn on_step_end(&mut self, step: &ObserveStep, _: SystemTime, error: Option<&str>) {
            if step.name == "TXN_BEGIN" && error.is_none() && !self.hit {
                self.hit = true;
                if self.watermark {
                    query(
                        &self.caller,
                        "UPDATE mysql.tidb_mview_refresh_info SET LAST_SUCCESS_READ_TSO=LAST_SUCCESS_READ_TSO+1000",
                    );
                } else {
                    query(&self.caller, "INSERT INTO src_runtime VALUES (4,3,40)");
                }
            }
        }
    }
    for watermark in [false, true] {
        let (f, session) = fixture();
        query(&session, "INSERT INTO src_runtime VALUES (5,4,50)");
        let mut observer = Preupdate {
            caller: session.clone(),
            watermark,
            hit: false,
        };
        run(&session, "complete delta apply", &mut observer)
            .1
            .unwrap();
        assert!(observer.hit);
        let actual = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        assert_eq!(
            actual,
            query(
                &session,
                "SELECT g,SUM(v),COUNT(1) FROM src_runtime GROUP BY g ORDER BY g"
            )
        );
        let read = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        )[0][0]
            .parse::<u64>()
            .unwrap();
        let reader = ConcreteSession::new(f.domain.clone());
        query(&reader, "USE test");
        reader.state.borrow_mut().snapshot_read_ts = Some(read);
        assert_eq!(
            query(
                &reader,
                "SELECT g,SUM(v),COUNT(1) FROM src_runtime GROUP BY g ORDER BY g"
            ),
            actual
        );
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlaceCutoverKeepsTiFlashProgressUntilCommit() {
    use astersql_domain_infosync as infosync;
    let original = infosync::getGlobalInfoSyncer().ok();
    let syncer = infosync::GlobalInfoSyncerInit(
        "nested-cutover".into(),
        Arc::new(|| 1),
        None,
        None,
        None,
        Default::default(),
        false,
        None,
    )
    .unwrap();
    let tiflash = infosync::NewMockTiFlash();
    infosync::SetMockTiFlash(tiflash.clone()).unwrap();
    for point in [
        "mockMViewRefreshOutOfPlaceCutoverAfterMigrateRefreshInfoError",
        "asyncNotifyEventError",
        "mockMViewRefreshOutOfPlaceCutoverBeforeCommitError",
    ] {
        let (f, session) = fixture();
        EnableMockDDLForTest(&f.domain).unwrap();
        f.domain
            .set_tiflash_replica_for_test("test", "mv_runtime", 1, true)
            .unwrap();
        query(
            &session,
            "create materialized view log on mv_runtime(g,s,cnt)",
        );
        let mut output = (*f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap()).clone();
        let old_log = output.ID;
        let policy = astersql_meta_model::group_3::PolicyInfo {
            ID: 77,
            Name: ast::NewCIStr("mv_oop_policy"),
            State: astersql_meta_model::SchemaState::Public,
            PlacementSettings: astersql_meta_model::group_3::PlacementSettings {
                Followers: 2,
                ..Default::default()
            },
        };
        let mut bytes = vec![0];
        bytes.extend(serde_json::to_vec(&policy).unwrap());
        let mut txn = f
            .domain
            .storage_handle()
            .with_storage(|store| store.Begin(&[]))
            .unwrap();
        txn.Set(
            super::normal_ddl_fixture::hash(b"Policies", b"Policy:77"),
            bytes,
        )
        .unwrap();
        txn.Commit(&kv::Context::default()).unwrap();
        output.PlacementPolicyRef = Some(astersql_meta_model::PolicyRefInfo {
            ID: 77,
            Name: policy.Name,
        });
        output.TiFlashReplica = Some(astersql_meta_model::TiFlashReplicaInfo {
            Count: 2,
            LocationLabels: vec!["zone".into()],
            Available: true,
            AvailablePartitionIDs: vec![old_log],
            ..Default::default()
        });
        save_meta(&f, output);
        let old_replica = f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap();
        syncer
            .tiflashReplicaManager
            .UpdateTiFlashProgressCache(old_log, 1.0);
        let old = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
        syncer
            .tiflashReplicaManager
            .UpdateTiFlashProgressCache(old, 0.75);
        let before_sources = query(
            &session,
            "SELECT * FROM mysql.tidb_mview_fast_refresh_source_info",
        );
        let input = f
            .domain
            .table_by_name("test", "$mlog$src_runtime")
            .unwrap()
            .ID;
        assert_eq!(
            query(
                &session,
                "select MVIEW_ID,MLOG_ID from mysql.tidb_mview_fast_refresh_source_info"
            ),
            vec![vec![old.to_string(), input.to_string()]]
        );
        let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        let watermark = query(
            &session,
            "SELECT MVIEW_ID,LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        );
        query(
            &session,
            &format!(
                "INSERT INTO mysql.tidb_mview_refresh_alert(MVIEW_ID,MVIEW_SCHEMA,MVIEW_NAME,ALERT_LEVEL,UPDATE_TIME) VALUES({old},'test','mv_runtime','warning',NOW())"
            ),
        );
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        let fault = astersql_testkit_testfailpoint::enable(
            &format!("github.com/pingcap/tidb/pkg/ddl/{point}"),
            "return(\"cutover injected failure\")",
        );
        let error = run(&session, "complete out of place", &mut Observer::default())
            .1
            .expect_err("cutover fault must roll back the real DDL transaction")
            .to_string();
        assert!(error.contains("cutover injected failure"), "{error}");
        assert_eq!(
            before_sources,
            query(
                &session,
                "SELECT * FROM mysql.tidb_mview_fast_refresh_source_info"
            )
        );
        drop(fault);
        assert_eq!(
            f.domain.table_by_name("test", "mv_runtime").unwrap().ID,
            old
        );
        assert_eq!(
            query(
                &session,
                "SELECT MVIEW_ID,LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            watermark
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            before
        );
        assert_eq!(
            query(
                &session,
                "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_alert"
            ),
            vec![vec![old.to_string()]]
        );
        assert_eq!(
            syncer
                .tiflashReplicaManager
                .GetTiFlashProgressFromCache(old),
            Some(0.75)
        );
        assert_eq!(
            syncer
                .tiflashReplicaManager
                .GetTiFlashProgressFromCache(old_log),
            Some(1.0)
        );
        assert_eq!(
            f.domain
                .table_by_name("test", "$mlog$mv_runtime")
                .unwrap()
                .ID,
            old_log
        );
        let base = f.domain.table_by_name("test", "src_runtime").unwrap();
        let schema = f.domain.info_schema();
        assert_eq!(
            schema
                .TableByID(base.MaterializedViewBase.as_ref().unwrap().MLogID)
                .unwrap()
                .ModelMeta()
                .unwrap()
                .MaterializedViewLog
                .as_ref()
                .unwrap()
                .DependentMViewIDs,
            vec![old]
        );
        query(
            &session,
            "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE OUT OF PLACE",
        );
        assert_eq!(
            syncer
                .tiflashReplicaManager
                .GetTiFlashProgressFromCache(old),
            None
        );
        assert_eq!(
            syncer
                .tiflashReplicaManager
                .GetTiFlashProgressFromCache(old_log),
            None
        );
        let replacement = f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap();
        assert_ne!(replacement.ID, old_log);
        assert_eq!(
            replacement.PlacementPolicyRef.as_ref().unwrap().Name.L,
            "mv_oop_policy"
        );
        let bundle =
            infosync::GetRuleBundle(&astersql_ddl_placement::GroupID(replacement.ID)).unwrap();
        assert!(!bundle.IsEmpty());
        let replica = replacement.TiFlashReplica.as_ref().unwrap();
        assert_eq!(replica.Count, 2);
        assert_eq!(replica.LocationLabels, ["zone"]);
        assert!(!replica.Available && replica.AvailablePartitionIDs.is_empty());
        assert!(old_replica.TiFlashReplica.as_ref().unwrap().Available);
        let rules = tiflash.GlobalTiFlashPlacementRules.read().unwrap();
        let rule = &rules[&format!("table-{}-r", replacement.ID)];
        assert_eq!(rule.Count, 2);
        assert_eq!(rule.LocationLabels, ["zone"]);
        drop(rules);
        assert!(
            query(
                &session,
                &format!("SELECT * FROM mysql.tidb_mview_refresh_alert WHERE MVIEW_ID={old}")
            )
            .is_empty()
        );
    }
    if let Some(original) = original {
        infosync::setGlobalInfoSyncer(original);
    }
}

#[test]
fn port_63ec01b244_complete_basic_history_fields_match_go() {
    let (_, session) = fixture();
    query(&session, "INSERT INTO src_runtime VALUES (4,2,3),(5,3,4)");
    query(
        &session,
        "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE DELTA APPLY",
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![
            vec!["1", "30", "2"],
            vec!["2", "33", "2"],
            vec!["3", "4", "1"]
        ]
    );
    assert_eq!(
        query(
            &session,
            "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist WHERE MVIEW_SCHEMA='TEST' AND MVIEW_NAME='MV_RUNTIME'"
        ),
        vec![vec!["1"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_STATUS,REFRESH_METHOD='complete delta apply manual',REFRESH_END_TIME IS NOT NULL,REFRESH_ROWS IS NULL,REFRESH_DURATION_SEC=CAST(TIMESTAMPDIFF(MICROSECOND,REFRESH_START_TIME,REFRESH_END_TIME) AS DECIMAL(18,6))/1000000,REFRESH_DURATION_SEC>=0,REFRESH_READ_TSO>0,REFRESH_COMMIT_TSO>REFRESH_READ_TSO,REFRESH_FAILED_REASON IS NULL FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["success", "1", "1", "1", "1", "1", "1", "1", "1"]]
    );
}

#[test]
fn port_63ec01b244_cutover_and_shadow_cleanup_register_gc_ranges() {
    check_shadow_gc(false, None);
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlaceBuildFailureCleansShadow() {
    for panic_at in [
        None,
        Some("OUT_OF_PLACE_CREATE_SHADOW"),
        Some("OUT_OF_PLACE_LOAD_SHADOW"),
    ] {
        check_shadow_gc(true, panic_at);
    }
}

fn check_shadow_gc(fail_build: bool, panic_at: Option<&'static str>) {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    let guard = (fail_build && panic_at.is_none()).then(|| astersql_testkit_testfailpoint::enable("github.com/pingcap/tidb/pkg/executor/mockRefreshMaterializedViewOutOfPlaceBuildErrorAfterLoadShadow", "return(\"shadow load failed\")"));
    let old_id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    let result = run(
        &session,
        "complete out of place",
        &mut Observer {
            panic_at,
            ..Default::default()
        },
    )
    .1;
    if fail_build {
        let error = result.unwrap_err().to_string();
        if panic_at.is_some() {
            assert!(error.contains("original refresh panic"), "{error}");
        } else {
            assert!(error.contains("shadow load failed"), "{error}");
            assert_eq!(
                query(
                    &session,
                    &format!(
                        "select refresh_status,refresh_method,refresh_read_tso is null,refresh_failed_reason is not null from mysql.tidb_mview_refresh_hist where mview_id={old_id} order by refresh_job_id desc limit 1"
                    )
                ),
                vec![vec!["failed", "complete out of place manual", "1", "1"]]
            );
        }
        assert!(query(&session, "show tables like '__mv_shadow_%'").is_empty());
        assert_eq!(
            f.domain.table_by_name("test", "mv_runtime").unwrap().ID,
            old_id
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
            before
        );
    } else {
        result.unwrap();
    }
    drop(guard);
    let action = if fail_build { 94 } else { 92 };
    let jobs = query(
        &session,
        "SELECT job_id FROM mysql.tidb_ddl_history ORDER BY job_id DESC LIMIT 20",
    );
    let job = jobs
        .iter()
        .filter_map(|row| {
            f.reader()
                .get_history_ddl_job(row[0].parse::<i64>().unwrap())
                .unwrap()
        })
        .find(|job| job.tp == action)
        .expect("real cutover/drop-shadow DDL history must exist");
    let pending = query(
        &session,
        &format!(
            "SELECT COUNT(*) FROM mysql.gc_delete_range WHERE job_id={}",
            job.id
        ),
    )[0][0]
        .parse::<u64>()
        .unwrap();
    let completed = query(
        &session,
        &format!(
            "SELECT COUNT(*) FROM mysql.gc_delete_range_done WHERE job_id={}",
            job.id
        ),
    )[0][0]
        .parse::<u64>()
        .unwrap();
    assert!(
        pending + completed > 0,
        "action {action}, job {} must retain physical-range cleanup",
        job.id
    );
}

#[test]
fn port_63ec01b244_purge_history_committed_after_refresh_begin_is_rejected() {
    struct PurgeDuringRefresh {
        caller: ConcreteSession,
        log: i64,
        cutoff: u64,
        hit: bool,
    }
    impl StepObserver for PurgeDuringRefresh {
        fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
        fn on_step_end(&mut self, step: &ObserveStep, _: SystemTime, error: Option<&str>) {
            if step.name == "TXN_BEGIN" && error.is_none() && !self.hit {
                self.hit = true;
                query(
                    &self.caller,
                    &format!(
                        "INSERT INTO mysql.tidb_mlog_purge_hist(PURGE_JOB_ID,MLOG_ID,BASE_TABLE_SCHEMA,BASE_TABLE_NAME,PURGE_METHOD,PURGE_START_TIME,PURGE_ROWS,PURGE_STATUS,PURGE_CUTOFF_TSO,LAST_HEARTBEAT_TIME) VALUES({},{},'test','src_runtime','manual',NOW(6),0,'running',{},NOW(6))",
                        self.cutoff + 1000,
                        self.log,
                        self.cutoff
                    ),
                );
            }
        }
    }
    for concurrent in [false, true] {
        let (f, session) = fixture();
        let watermark = query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info",
        );
        let last = watermark[0][0].parse::<u64>().unwrap();
        let log = f
            .domain
            .table_by_name("test", "src_runtime")
            .unwrap()
            .MaterializedViewBase
            .as_ref()
            .unwrap()
            .MLogID;
        query(
            &session,
            &format!("UPDATE mysql.tidb_mlog_purge_info SET LAST_PURGED_TSO={last}"),
        );
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        let mut observer = PurgeDuringRefresh {
            caller: session.clone(),
            log,
            cutoff: last + 1,
            hit: false,
        };
        if !concurrent {
            observer.on_step_end(
                &astersql_executor::mview_refresh_steps::new_step_set(
                    ast::RefreshMaterializedViewMode::Fast,
                )[0],
                SystemTime::now(),
                None,
            );
        }
        let error = run(&session, "fast", &mut observer)
            .1
            .unwrap_err()
            .to_string();
        assert!(observer.hit);
        assert!(
            error.contains("may have been purged beyond LAST_SUCCESS_READ_TSO"),
            "{error}"
        );
        assert_eq!(
            query(
                &session,
                "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
            ),
            watermark
        );
    }
}

#[test]
fn port_63ec01b244_all_maintain_session_variables_restore() {
    let (_, caller) = fixture();
    let settings = [
        (
            "tidb_mview_maintain_mem_quota",
            "tidb_mem_quota_query",
            "4096",
        ),
        (
            "tidb_mview_maintain_isolation_read_engines",
            "tidb_isolation_read_engines",
            "tikv",
        ),
        (
            "tidb_mview_maintain_import_threads",
            "tidb_mview_maintain_import_threads",
            "12",
        ),
        (
            "tidb_mview_maintain_import_disk_quota",
            "tidb_mview_maintain_import_disk_quota",
            "64gib",
        ),
        ("tidb_max_tiflash_threads", "tidb_max_tiflash_threads", "8"),
        (
            "tidb_max_bytes_before_tiflash_external_join",
            "tidb_max_bytes_before_tiflash_external_join",
            "101",
        ),
        (
            "tidb_max_bytes_before_tiflash_external_group_by",
            "tidb_max_bytes_before_tiflash_external_group_by",
            "202",
        ),
        (
            "tidb_max_bytes_before_tiflash_external_sort",
            "tidb_max_bytes_before_tiflash_external_sort",
            "303",
        ),
        (
            "tiflash_mem_quota_query_per_node",
            "tiflash_mem_quota_query_per_node",
            "404",
        ),
        (
            "tiflash_query_spill_ratio",
            "tiflash_query_spill_ratio",
            "0.75",
        ),
        (
            "tiflash_fine_grained_shuffle_stream_count",
            "tiflash_fine_grained_shuffle_stream_count",
            "16",
        ),
        (
            "tiflash_fine_grained_shuffle_batch_size",
            "tiflash_fine_grained_shuffle_batch_size",
            "4096",
        ),
    ];
    for (source, _, value) in settings {
        query(&caller, &format!("SET {source}='{value}'"));
    }
    for best_effort in [false, true] {
        let internal = ConcreteSession::new(caller.domain.clone());
        let table = caller.domain.table_by_name("test", "mv_runtime").unwrap();
        let info = table.MaterializedView.as_ref().unwrap();
        let before = settings
            .iter()
            .map(|(_, target, _)| internal.session_vars.GetSystemVar(target))
            .collect::<Vec<_>>();
        {
            let _guard =
                super::mview_refresh::initialize_session(&internal, info, &caller, best_effort)
                    .unwrap();
            for (_, target, expected) in settings {
                assert_eq!(
                    internal.session_vars.GetSystemVar(target).as_deref(),
                    Some(expected),
                    "{target}"
                );
            }
        }
        assert_eq!(
            settings
                .iter()
                .map(|(_, target, _)| internal.session_vars.GetSystemVar(target))
                .collect::<Vec<_>>(),
            before
        );
    }
}

#[test]
fn port_63ec01b244_finalize_and_cleanup_failure_keeps_committed_rows() {
    let (_, session) = fixture();
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    let _finalize = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/executor/mockFinalizeRefreshHistError",
        "return(true)",
    );
    let _cleanup = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/executor/mockReleaseMVRefreshAdvisoryLockFullyCount",
        "return(0)",
    );
    let error = run(&session, "complete delta apply", &mut Observer::default())
        .1
        .expect_err("cleanup invariant failure after commit must remain visible")
        .to_string();
    assert!(
        error.contains("advisory lock cleanup invariant violated"),
        "{error}"
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![
            vec!["1", "30", "2"],
            vec!["2", "30", "1"],
            vec!["3", "40", "1"]
        ]
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_STATUS,REFRESH_END_TIME IS NULL,REFRESH_FAILED_REASON IS NULL FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["running", "1", "1"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT COUNT(*) FROM mysql.tidb_mview_refresh_hist WHERE REFRESH_STATUS='failed'"
        ),
        vec![vec!["0"]]
    );
}

#[test]
fn port_63ec01b244_cancel_watcher_stops_before_creating_shadow() {
    struct CancelBeforeShadow {
        caller: ConcreteSession,
        watched: Arc<AtomicBool>,
        hit: bool,
    }
    impl StepObserver for CancelBeforeShadow {
        fn on_step_start(&mut self, step: &ObserveStep, _: SystemTime) {
            if step.name != "OUT_OF_PLACE_CREATE_SHADOW" || self.hit {
                return;
            }
            self.hit = true;
            let job = query(&self.caller, "SELECT REFRESH_JOB_ID FROM mysql.tidb_mview_refresh_hist WHERE REFRESH_STATUS='running'")[0][0].clone();
            query(
                &self.caller,
                &format!("CANCEL MATERIALIZED VIEW REFRESH JOB {job}"),
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.watched.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "watcher must consume the committed cancel request"
                );
                std::thread::park_timeout(Duration::from_millis(2));
            }
        }
        fn on_step_end(&mut self, _: &ObserveStep, _: SystemTime, _: Option<&str>) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
    }
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    let jobs = query(&session, "SELECT COUNT(*) FROM mysql.tidb_ddl_history");
    let before = query(&session, "SELECT * FROM mv_runtime ORDER BY g");
    let watched = Arc::new(AtomicBool::new(false));
    let callback = watched.clone();
    let _watcher = astersql_testkit_testfailpoint::enable_concurrent_call(
        "github.com/pingcap/tidb/pkg/executor/mvTaskCancelWatcherRequested",
        move || {
            callback.store(true, Ordering::Release);
        },
    );
    let _interval = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/executor/mockMVTaskMonitorPollInterval",
        "return(5)",
    );
    let mut observer = CancelBeforeShadow {
        caller: session.clone(),
        watched,
        hit: false,
    };
    let error = run(&session, "complete out of place", &mut observer)
        .1
        .unwrap_err()
        .to_string();
    assert!(
        observer.hit && error.contains("canceled manually"),
        "{error}"
    );
    assert_eq!(
        query(&session, "SELECT COUNT(*) FROM mysql.tidb_ddl_history"),
        jobs,
        "a canceled refresh must not create and subsequently drop a shadow"
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        before
    );
    assert_eq!(
        query(
            &session,
            "SELECT REFRESH_STATUS FROM mysql.tidb_mview_refresh_hist"
        ),
        vec![vec!["failed"]]
    );
}

#[test]
fn port_63ec01b244_execution_variable_apply_failure_matrix() {
    for (mode, automatic, single) in [
        ("complete delta apply", false, false),
        ("complete delta apply", true, false),
        ("complete delta apply", false, true),
        ("complete delta apply", true, true),
        ("complete out of place", true, false),
        ("complete out of place", true, true),
    ] {
        let (f, session) = fixture();
        EnableMockDDLForTest(&f.domain).unwrap();
        query(&session, "SET tidb_max_tiflash_threads=8");
        query(
            &session,
            "SET tidb_max_bytes_before_tiflash_external_join=101",
        );
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        let point = if single {
            "github.com/pingcap/tidb/pkg/ddl/mockMViewExecutionSessionVarApplyError"
        } else {
            "github.com/pingcap/tidb/pkg/executor/mockRefreshExecutionSessionVarsApplyError"
        };
        let guard = astersql_testkit_testfailpoint::enable(
            point,
            if single {
                "return(\"tidb_max_tiflash_threads\")"
            } else {
                "return(true)"
            },
        );
        session.state.borrow_mut().in_restricted_sql = automatic;
        let result = session.execute(&format!("REFRESH MATERIALIZED VIEW mv_runtime {mode}"));
        session.state.borrow_mut().in_restricted_sql = false;
        if automatic {
            result.unwrap();
            assert_eq!(
                query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
                vec![
                    vec!["1", "30", "2"],
                    vec!["2", "30", "1"],
                    vec!["3", "40", "1"]
                ]
            );
            let internal = ConcreteSession::new(f.domain.clone());
            let view = f.domain.table_by_name("test", "mv_runtime").unwrap();
            let default_threads = internal
                .session_vars
                .GetSystemVar("tidb_max_tiflash_threads");
            {
                let _settings = super::mview_refresh::initialize_session(
                    &internal,
                    view.MaterializedView.as_ref().unwrap(),
                    &session,
                    true,
                )
                .unwrap();
                assert_eq!(
                    internal
                        .session_vars
                        .GetSystemVar("tidb_max_tiflash_threads"),
                    default_threads
                );
                if single {
                    assert_eq!(
                        internal
                            .session_vars
                            .GetSystemVar("tidb_max_bytes_before_tiflash_external_join")
                            .as_deref(),
                        Some("101")
                    );
                }
            }
            assert_eq!(
                internal
                    .session_vars
                    .GetSystemVar("tidb_max_tiflash_threads"),
                default_threads
            );
        } else {
            let error = result
                .err()
                .expect("manual application failure must be returned")
                .to_string();
            assert!(
                error.contains(if single {
                    "tidb_max_tiflash_threads"
                } else {
                    "mock refresh execution session vars apply error"
                }),
                "{error}"
            );
        }
        assert_eq!(
            session
                .session_vars
                .GetSystemVar("tidb_max_tiflash_threads")
                .as_deref(),
            Some("8")
        );
        assert_eq!(
            session
                .session_vars
                .GetSystemVar("tidb_max_bytes_before_tiflash_external_join")
                .as_deref(),
            Some("101")
        );
        drop(guard);
    }
}

#[test]
fn TestMaterializedViewRefreshCompleteConcurrentNowait() {
    let (f, session) = fixture();
    let locker = ConcreteSession::new(f.domain.clone());
    locker
        .connection_id
        .store(101, std::sync::atomic::Ordering::Release);
    let mv = f.domain.table_by_name("test", "mv_runtime").unwrap();
    let lock = format!("mv_refresh_{}_{}", mv.DBID, mv.ID);
    assert_eq!(
        query(&locker, &format!("select get_lock('{lock}',1)")),
        vec![vec!["1"]]
    );
    for method in [
        "fast",
        "complete delta apply",
        "complete in place",
        "complete out of place",
    ] {
        let err = run(&session, method, &mut Observer::default())
            .1
            .unwrap_err();
        assert!(err.to_string().contains("[executor:8182]materialized view advisory lock conflict: another refresh or materialized view log creation is running for materialized view test.mv_runtime"), "{method}: {err}");
        assert!(
            astersql_util_dbterror_exeerrors::exeerrors::ErrMVAdvisoryLockConflict
                .Equal(Some(&err.into_shared()))
        );
    }
    assert_eq!(
        query(&locker, &format!("select release_lock('{lock}')")),
        vec![vec!["1"]]
    );
}

#[test]
fn TestPurgeMaterializedViewLogNowaitConflict() {
    let (f, session) = fixture();
    let locker = ConcreteSession::new(f.domain.clone());
    locker
        .connection_id
        .store(101, std::sync::atomic::Ordering::Release);
    let log = f.domain.table_by_name("test", "$mlog$src_runtime").unwrap();
    let lock = format!("mlog_purge_{}", log.ID);
    assert_eq!(
        query(&locker, &format!("select get_lock('{lock}',1)")),
        vec![vec!["1"]]
    );
    let err = session
        .execute("purge materialized view log on src_runtime")
        .err()
        .unwrap();
    assert_eq!(
        err.to_string(),
        "[executor:8182]materialized view advisory lock conflict: another purge or materialized view cutover is running for materialized view log on test.src_runtime, please retry later"
    );
    assert_eq!(
        query(&locker, &format!("select release_lock('{lock}')")),
        vec![vec!["1"]]
    );
}

#[test]
fn port_63ec01b244_complete_refresh_nowait_and_outer_timestamp_semantics() {
    let (f, session) = fixture();
    let locker = ConcreteSession::new(f.domain.clone());
    query(&locker, "BEGIN PESSIMISTIC");
    query(
        &locker,
        "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_info FOR UPDATE",
    );
    let error = run(&session, "complete delta apply", &mut Observer::default())
        .1
        .unwrap_err()
        .to_string();
    assert!(error.contains("NOWAIT"), "{error}");
    query(&locker, "ROLLBACK");
    query(
        &session,
        "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE DELTA APPLY",
    );
    query(&session, "SET time_zone='+08:00'");
    query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
    let millis = chrono::Utc::now().timestamp_millis() + 50;
    let target = (millis as u64) << 18;
    let local = chrono::DateTime::from_timestamp_millis(millis)
        .unwrap()
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string();
    query(&session, &format!("SET @outer_refresh_target='{local}'"));
    std::thread::park_timeout(Duration::from_millis(80));
    query(
        &session,
        "REFRESH MATERIALIZED VIEW mv_runtime FAST AS OF TIMESTAMP @outer_refresh_target",
    );
    assert_eq!(
        query(
            &session,
            "SELECT LAST_SUCCESS_READ_TSO FROM mysql.tidb_mview_refresh_info"
        ),
        vec![vec![target.to_string()]]
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![
            vec!["1", "30", "2"],
            vec!["2", "30", "1"],
            vec!["3", "40", "1"]
        ]
    );
}

#[test]
fn port_66d0e9e835_materialized_show_lists_definitions_and_checkpoints() {
    let (f, session) = fixture();
    let view = f.domain.table_by_name("test", "mv_runtime").unwrap();
    assert_eq!(
        query(
            &session,
            &format!("show materialized views where mview_id={}", view.ID)
        ),
        vec![vec![view.ID.to_string(), "mv_runtime".into()]]
    );
    assert!(
        session
            .execute("show materialized views from absent_schema")
            .is_err()
    );
    let base = f.domain.table_by_name("test", "src_runtime").unwrap();
    let log = f
        .domain
        .info_schema()
        .TableByID(base.MaterializedViewBase.as_ref().unwrap().MLogID)
        .unwrap();
    let mut typed = session
        .execute("show materialized views")
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        typed.result_fields[0]
            .as_ref()
            .unwrap()
            .column
            .FieldType
            .GetType(),
        astersql_parser_mysql::r#type::TypeLonglong
    );
    assert_eq!(
        typed.result_fields[1]
            .as_ref()
            .unwrap()
            .column
            .FieldType
            .GetType(),
        astersql_parser_mysql::r#type::TypeVarchar
    );
    typed.close().unwrap();
    query(&session, "begin");
    let caller_ts = session
        .state
        .borrow()
        .transaction
        .as_ref()
        .unwrap()
        .StartTS();
    query(&session, "show materialized view mv_runtime remain_logs");
    assert_eq!(
        session
            .state
            .borrow()
            .transaction
            .as_ref()
            .unwrap()
            .StartTS(),
        caller_ts
    );
    query(&session, "rollback");
    let rows = query(&session, "show materialized views");
    assert_eq!(rows, vec![vec![view.ID.to_string(), "mv_runtime".into()]]);
    assert!(
        query(
            &session,
            "show materialized views where mview_name='absent'"
        )
        .is_empty()
    );
    assert_eq!(query(&session, "show materialized views like 'mv_%'"), rows);
    assert_eq!(
        query(&session, "show materialized view logs")[0][1],
        log.0.name.original
    );
    assert!(query(&session, "show materialized view logs like 'test.$mlog$%'").is_empty());
    assert!(
        query(&session, "show create materialized view mv_runtime")[0][1]
            .starts_with("CREATE MATERIALIZED VIEW `mv_runtime`")
    );
    assert!(
        query(&session, "show create materialized view log on src_runtime")[0][1]
            .starts_with("CREATE MATERIALIZED VIEW LOG ON `src_runtime`")
    );
    assert_eq!(
        query(&session, "show materialized view mv_runtime remain_logs")[0][4],
        "0"
    );
    query(
        &session,
        "insert into src_runtime values (4,3,40),(5,3,50),(6,4,60)",
    );
    assert_eq!(
        query(&session, "show materialized view mv_runtime remain_logs")[0][4],
        "3"
    );
    query(&session, "refresh materialized view mv_runtime fast");
    assert_eq!(
        query(&session, "show materialized view mv_runtime remain_logs")[0][4],
        "0"
    );
    assert_eq!(
        query(
            &session,
            "show materialized view log on src_runtime wait_purge"
        )[0][4],
        "3"
    );
    assert!(
        session
            .execute("show materialized view src_runtime remain_logs")
            .err()
            .unwrap()
            .to_string()
            .contains("MATERIALIZED VIEW")
    );
    query(&session, "create temporary table src_runtime (x int)");
    assert!(
        query(&session, "show create materialized view log on src_runtime")[0][1]
            .contains("`id`, `g`, `v`")
    );
}

#[test]
fn port_66d0e9e835_materialized_grant_and_show_privileges() {
    let (f, session) = fixture();
    query(&session, "create user 'show_mv_28'@'%'");
    let mut user = ConcreteSession::new(f.domain.clone());
    user.login_user = Some("show_mv_28".into());
    user.login_host = Some("%".into());
    user.authenticated_host = Some("%".into());
    assert!(query(&user, "show materialized views from test").is_empty());
    assert!(
        user.execute("show materialized view test.mv_runtime remain_logs")
            .err()
            .unwrap()
            .to_string()
            .contains("SHOW VIEW command denied")
    );
    query(
        &session,
        "grant show view on test.mv_runtime to 'show_mv_28'@'%'",
    );
    assert_eq!(query(&user, "show materialized views from test").len(), 1);
    assert_eq!(
        query(&user, "show materialized view test.mv_runtime remain_logs")[0][4],
        "0"
    );
    assert!(
        user.execute("show create materialized view test.mv_runtime")
            .err()
            .unwrap()
            .to_string()
            .contains("SELECT command denied")
    );
    query(
        &session,
        "grant select on test.mv_runtime to 'show_mv_28'@'%'",
    );
    assert_eq!(
        query(&user, "show create materialized view test.mv_runtime").len(),
        1
    );
    assert!(query(&user, "show materialized view logs from test").is_empty());
    query(
        &session,
        "grant show view on test.`$mlog$src_runtime` to 'show_mv_28'@'%'",
    );
    assert_eq!(
        query(&user, "show materialized view logs from test").len(),
        1
    );
    assert!(
        user.execute("show create materialized view log on test.src_runtime")
            .err()
            .unwrap()
            .to_string()
            .contains("SELECT command denied")
    );
    query(
        &session,
        "grant select on test.`$mlog$src_runtime` to 'show_mv_28'@'%'",
    );
    query(
        &session,
        "grant all privileges on test.`$mlog$src_runtime` to 'show_mv_28'@'%'",
    );
    assert_eq!(
        query(
            &user,
            "show create materialized view log on test.src_runtime"
        )
        .len(),
        1
    );
    let grants = query(
        &session,
        "select Table_priv, Column_priv from mysql.tables_priv where User='show_mv_28' and Table_name='$mlog$src_runtime'",
    );
    assert!(grants[0][0].contains("Operate View"));
    assert!(!grants[0][0].contains("Insert"));
    assert_eq!(grants[0][1], "");
    query(
        &session,
        "revoke select on test.mv_runtime from 'show_mv_28'@'%'",
    );
    assert!(
        user.execute("show create materialized view test.mv_runtime")
            .err()
            .unwrap()
            .to_string()
            .contains("SELECT command denied")
    );
    query(&user, "show materialized view test.mv_runtime remain_logs");
    query(
        &session,
        "revoke show view on test.mv_runtime from 'show_mv_28'@'%'",
    );
    assert!(
        user.execute("show materialized view test.mv_runtime remain_logs")
            .err()
            .unwrap()
            .to_string()
            .contains("SHOW VIEW command denied")
    );
    for sql in [
        "grant insert on test.mv_runtime to 'show_mv_28'@'%'",
        "grant update on test.`$mlog$src_runtime` to 'show_mv_28'@'%'",
    ] {
        assert!(
            session
                .execute(sql)
                .err()
                .unwrap()
                .to_string()
                .contains("cannot grant")
        );
    }
}

#[test]
fn port_66d0e9e835_original_go_materialized_view_setup() {
    let (_f, session) = super::mview_sql_ddl_test::setup(&[
        "create table t (a int not null, b int not null)",
        "create materialized view log on t (a, b) purge next date_add(now(), interval 1 hour)",
        "create materialized view mv (a, s, cnt) as select a, sum(b), count(1) from t group by a",
    ]);
    query(&session, "show materialized views");
}

#[test]
fn hist_time_uses_location() {
    use chrono::{DateTime, FixedOffset, Timelike, Utc};
    let input = "2026-06-14T12:00:00.123456789Z"
        .parse::<DateTime<Utc>>()
        .unwrap();
    for (seconds, expected) in [
        (8 * 3600, "2026-06-14 20:00:00.123456 +0800"),
        (0, "2026-06-14 12:00:00.123456 +0000"),
    ] {
        let time = astersql_executor::mview_task::hist_time(Some(input.into())).unwrap();
        let local =
            DateTime::<Utc>::from(time).with_timezone(&FixedOffset::east_opt(seconds).unwrap());
        assert_eq!(
            local.format("%Y-%m-%d %H:%M:%S%.6f %z").to_string(),
            expected
        );
        assert_eq!(local.nanosecond(), 123456000);
    }
}

#[test]
fn materialized_schedule_runtime_uses_schedule_sql_mode() {
    use astersql_parser_mysql::r#const::GetSQLMode;
    let f = Fixture::new();
    let session = ConcreteSession::new(f.domain.clone());
    let allow = "ALLOW_INVALID_DATES";
    let strict = "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO";
    let evaluate = |sql: &str, mode: &str| {
        let mode = GetSQLMode(mode).unwrap();
        let mut parser = astersql_parser::New();
        parser.SetSQLMode(mode);
        let stmt = parser
            .ParseOneStmt(&format!("SELECT {sql}"), "", "")
            .unwrap();
        let select = stmt.as_any().downcast_ref::<ast::SelectStmt>().unwrap();
        let expr = select.Fields.Fields[0].Expr.as_ref().unwrap();
        super::mview_ddl::evaluate_materialized_schedule(expr, mode)
    };
    query(&session, &format!("set @@session.sql_mode='{strict}'"));
    let invalid = evaluate("CAST('2026-02-31' AS DATE)", allow)
        .unwrap()
        .unwrap();
    assert_eq!(invalid.String(), "2026-02-31");
    assert_eq!(session.state.borrow().sql_mode, strict);
    query(&session, &format!("set @@session.sql_mode='{allow}'"));
    let err = evaluate("'2026-02-31 00:00:00'", strict).unwrap_err();
    assert!(
        err.to_string().contains("expected DATE/DATETIME/TIMESTAMP"),
        "{err}"
    );
    let date = evaluate("CAST('2026-02-28' AS DATE)", strict)
        .unwrap()
        .unwrap();
    assert_eq!(date.Type(), astersql_parser_mysql::r#type::TypeDate);
    assert_eq!(session.state.borrow().sql_mode, allow);
}

#[test]
fn advisory_lock_contention_preserves_only_the_owner() {
    use super::system_session::{SystemSessionCallbacks, SystemSessionPool};

    let f = Fixture::new();
    // Count only this pair's checkouts. Other background tasks can borrow
    // system sessions independently of either GET_LOCK attempt.
    let active = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
    let pool = SystemSessionPool::new_with_callbacks(
        f.domain.clone(),
        SystemSessionCallbacks {
            borrowed: {
                let active = active.clone();
                Arc::new(move |session| {
                    assert!(active.lock().unwrap().insert(session.session_id()));
                })
            },
            returned: {
                let active = active.clone();
                Arc::new(move |id| {
                    assert!(active.lock().unwrap().remove(&id));
                })
            },
            ..Default::default()
        },
    );
    let owner = ConcreteSession::new(f.domain.clone());
    let contender = ConcreteSession::new(f.domain.clone());
    owner.set_advisory_session_pool(pool.clone());
    contender.set_advisory_session_pool(pool.clone());
    assert!(active.lock().unwrap().is_empty());
    owner
        .connection_id
        .store(101, std::sync::atomic::Ordering::Release);
    contender
        .connection_id
        .store(102, std::sync::atomic::Ordering::Release);
    let key = (runtime_domain_id(&f.domain), "mygloballock".to_owned());
    let held = || {
        super::system_query::RUNTIME_USER_LOCKS
            .lock()
            .unwrap()
            .get(&key)
            .copied()
    };
    assert_eq!(held(), None);
    assert_eq!(
        query(&owner, "select get_lock('mygloballock',1)"),
        vec![vec!["1"]]
    );
    assert_eq!(held(), Some((owner.connection_id(), 1)));
    let owner_leases = active.lock().unwrap().clone();
    assert_eq!(owner_leases.len(), 1);
    for timeout in [1, 0] {
        assert_eq!(
            query(
                &contender,
                &format!("select get_lock('mygloballock',{timeout})")
            ),
            vec![vec!["0"]]
        );
        assert_eq!(held(), Some((owner.connection_id(), 1)));
        assert_eq!(*active.lock().unwrap(), owner_leases);
        assert_eq!(
            query(&contender, "select release_lock('mygloballock')"),
            vec![vec!["0"]]
        );
    }
    assert_eq!(
        query(&owner, "select release_lock('mygloballock')"),
        vec![vec!["1"]]
    );
    assert_eq!(held(), None);
    assert!(active.lock().unwrap().is_empty());
    pool.close();
}

#[test]
fn fast_min_refresh_uses_remaining_group_index() {
    let (f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int not null,g int not null,v int not null,index idx_ab(id,g),index idx_ba(g,id))",
        "(1,2,10)",
        "CREATE TABLE mv_runtime (id int not null,g int not null,minc int,cnt bigint not null)",
        "SELECT id,g,MIN(v),COUNT(1) FROM test.src_runtime GROUP BY id,g",
    );
    EnableMockDDLForTest(&f.domain).unwrap();
    query(&session, "DROP INDEX idx_ab ON src_runtime");
    query(&session, "INSERT INTO src_runtime VALUES (1,2,5)");
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    assert_eq!(
        query(&session, "SELECT id,g,minc,cnt FROM mv_runtime"),
        vec![vec!["1", "2", "5", "2"]]
    );
}

#[test]
fn fast_sum_refresh_reads_logged_column_updates_and_inserts() {
    let (_f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int not null,g int not null,v int not null)",
        "(1,10,100),(1,20,200),(2,30,300)",
        "CREATE TABLE mv_runtime (id int not null,s decimal(65,0) not null,cnt bigint not null)",
        "SELECT id,SUM(v),COUNT(1) FROM test.src_runtime GROUP BY id",
    );
    let rows = "SELECT id,s,cnt FROM mv_runtime ORDER BY id";
    assert_eq!(
        query(&session, rows),
        vec![vec!["1", "300", "2"], vec!["2", "300", "1"]]
    );
    query(&session, "UPDATE src_runtime SET v=150 WHERE id=1 AND g=10");
    query(&session, "INSERT INTO src_runtime VALUES (2,40,400)");
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    assert_eq!(
        query(&session, rows),
        vec![vec!["1", "350", "2"], vec!["2", "700", "2"]]
    );
}

#[test]
fn mlog_tracked_and_untracked_updates_preserve_before_and_after_values() {
    let f = Fixture::new();
    BootstrapCanonicalDomain(f.domain.clone()).unwrap();
    let session = ConcreteSession::new(f.domain.clone());
    for sql in [
        "use test",
        "set tidb_mview_enable=on",
        "create table t_mlog_add_column (id int not null, n int not null, s varchar(10) not null, d date not null, note text not null, untouched int)",
        "insert into t_mlog_add_column values (1, 7, 'old', '2026-01-02', 'memo', 100)",
        "create materialized view log on t_mlog_add_column (id,n,s,d,note)",
    ] {
        query(&session, sql);
    }
    let create = query(
        &session,
        "show create materialized view log on t_mlog_add_column",
    );
    assert!(
        create[0][1].contains(
            "CREATE MATERIALIZED VIEW LOG ON `t_mlog_add_column` (`id`, `n`, `s`, `d`, `note`)"
        ),
        "{create:?}"
    );
    query(
        &session,
        "update t_mlog_add_column set untouched=101 where id=1",
    );
    assert!(query(&session, "select * from `$mlog$t_mlog_add_column`").is_empty());
    query(&session, "update t_mlog_add_column set s='new' where id=1");
    let mut rows = query(
        &session,
        "select id,n,s,cast(d as char),note,`_MLOG$_DML_TYPE`,`_MLOG$_OLD_NEW` from `$mlog$t_mlog_add_column`",
    );
    rows.sort();
    assert_eq!(
        rows,
        vec![
            vec!["1", "7", "new", "2026-01-02", "memo", "U", "1"],
            vec!["1", "7", "old", "2026-01-02", "memo", "U", "-1"]
        ]
    );
}

#[test]
fn mlog_stored_generated_column_update_records_both_images() {
    let f = Fixture::new();
    BootstrapCanonicalDomain(f.domain.clone()).unwrap();
    let session = ConcreteSession::new(f.domain.clone());
    for sql in [
        "use test",
        "set tidb_mview_enable=on",
        "create table t_add_mlog_unsupported (id int, b blob, j json, g1 int, g2 int as (g1 + 1) stored)",
        "insert into t_add_mlog_unsupported (id,g1) values (1,10)",
        "create materialized view log on t_add_mlog_unsupported (id,g2)",
        "update t_add_mlog_unsupported set g1=20 where id=1",
    ] {
        query(&session, sql);
    }
    let mut rows = query(
        &session,
        "select id,g2,`_MLOG$_DML_TYPE`,`_MLOG$_OLD_NEW` from `$mlog$t_add_mlog_unsupported` where `_MLOG$_DML_TYPE`='U'",
    );
    rows.sort();
    assert_eq!(
        rows,
        vec![vec!["1", "11", "U", "-1"], vec!["1", "21", "U", "1"]]
    );
}

#[test]
fn materialized_view_alias_and_count_column_results() {
    for (definition, ddl, expected) in [
        (
            "SELECT g,COUNT(v),COUNT(1) FROM test.src_runtime GROUP BY g",
            "CREATE TABLE mv_runtime (g int not null,cnt_v bigint not null,cnt bigint not null)",
            vec![vec!["1", "2", "2"], vec!["2", "1", "1"]],
        ),
        (
            "SELECT x.g,COUNT(1) FROM test.src_runtime x WHERE x.v>0 GROUP BY x.g",
            "CREATE TABLE mv_runtime (g int not null,cnt bigint not null)",
            vec![vec!["1", "2"], vec!["2", "1"]],
        ),
        (
            "SELECT g AS k,COUNT(1) FROM test.src_runtime GROUP BY g",
            "CREATE TABLE mv_runtime (k int not null,cnt bigint not null)",
            vec![vec!["1", "2"], vec!["2", "1"]],
        ),
    ] {
        let (_f, session) = fixture_definition(
            "CREATE TABLE src_runtime (id int primary key,g int not null,v int not null)",
            "(1,1,10),(2,1,5),(3,2,7)",
            ddl,
            definition,
        );
        query(
            &session,
            "REFRESH MATERIALIZED VIEW mv_runtime COMPLETE IN PLACE",
        );
        assert_eq!(
            query(&session, "SELECT * FROM mv_runtime ORDER BY 1"),
            expected,
            "{definition}"
        );
    }
}

fn minmax_index_fixture(predicate: &str) -> (Fixture, ConcreteSession) {
    let (f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int not null,g int not null,v int not null,index idx_ab(id,g),index idx_ba(g,id))",
        "(1,2,10)",
        "CREATE TABLE mv_runtime (id int not null,g int not null,minc int,cnt bigint not null)",
        &format!("SELECT id,g,MIN(v),COUNT(1) FROM test.src_runtime {predicate} GROUP BY id,g"),
    );
    EnableMockDDLForTest(&f.domain).unwrap();
    (f, session)
}

fn assert_minmax_dependency(error: &str) {
    assert!(
        error.contains("required by materialized view mv_runtime"),
        "{error}"
    );
    assert!(error.contains("MIN/MAX fast refresh"), "{error}");
}

#[test]
fn mview_ddl_last_minmax_index() {
    for (first, last) in [
        (
            "DROP INDEX idx_ab ON src_runtime",
            "ALTER TABLE src_runtime DROP INDEX idx_ba",
        ),
        (
            "ALTER TABLE src_runtime ALTER INDEX idx_ab INVISIBLE",
            "ALTER TABLE src_runtime ALTER INDEX idx_ba INVISIBLE",
        ),
    ] {
        let (_f, session) = minmax_index_fixture("WHERE v > 0");
        query(&session, first);
        assert_minmax_dependency(&session.execute(last).err().expect(last).to_string());
    }
}

#[test]
fn mview_ddl_concurrent_minmax_index_drop() {
    let (f, session) = minmax_index_fixture("");
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let threads = ["idx_ab", "idx_ba"].map(|index| {
            let domain = f.domain.clone();
            let start = &barrier;
            scope.spawn(move || {
                let worker = ConcreteSession::new(domain);
                start.wait();
                worker
                    .execute(&format!("DROP INDEX {index} ON test.src_runtime"))
                    .err()
                    .map(|e| e.to_string())
            })
        });
        threads.map(|t| t.join().unwrap())
    });
    let errors = results.into_iter().flatten().collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_minmax_dependency(&errors[0]);
    query(&session, "INSERT INTO src_runtime VALUES (1,2,5)");
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    assert_eq!(
        query(&session, "SELECT id,g,minc,cnt FROM mv_runtime"),
        vec![vec!["1", "2", "5", "2"]]
    );
}

#[test]
fn mview_ddl_related_tables_reject_rename_and_log_alter() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    for (sql, part) in [
        (
            "RENAME TABLE `$mlog$src_runtime` TO `$mlog$t2`",
            "RENAME TABLE on materialized view log table",
        ),
        (
            "RENAME TABLE src_runtime TO t2",
            "RENAME TABLE on base table with materialized view dependencies",
        ),
        (
            "RENAME TABLE mv_runtime TO mv2",
            "RENAME TABLE on materialized view table",
        ),
        (
            "ALTER TABLE `$mlog$src_runtime` ADD COLUMN c int",
            "ALTER TABLE on materialized view log table",
        ),
    ] {
        let error = session.execute(sql).err().expect(sql).to_string();
        assert!(error.contains(part), "{sql}: {error}");
    }
}

#[test]
fn mview_ddl_nonclustered_primary_minmax_index() {
    let (f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int not null primary key nonclustered,g int not null,v int not null)",
        "(1,2,10)",
        "CREATE TABLE mv_runtime (id int not null,minc int,cnt bigint not null)",
        "SELECT id,MIN(v),COUNT(1) FROM test.src_runtime GROUP BY id",
    );
    EnableMockDDLForTest(&f.domain).unwrap();
    let err = session
        .execute("ALTER TABLE src_runtime DROP PRIMARY KEY")
        .err()
        .expect("required primary key");
    assert_minmax_dependency(&err.to_string());
}

#[test]
fn mview_ddl_replace_minmax_index() {
    let (f, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int not null,g int not null,v int not null,index idx_ab(id,g))",
        "(1,2,10)",
        "CREATE TABLE mv_runtime (id int not null,g int not null,minc int,cnt bigint not null)",
        "SELECT id,g,MIN(v),COUNT(1) FROM test.src_runtime GROUP BY id,g",
    );
    EnableMockDDLForTest(&f.domain).unwrap();
    query(
        &session,
        "ALTER TABLE src_runtime DROP INDEX idx_ab, ADD INDEX idx_ba(g,id)",
    );
    let indexes = || {
        f.domain
            .table_by_name("test", "src_runtime")
            .unwrap()
            .Indices
            .iter()
            .map(|i| i.Name.L.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(indexes(), ["idx_ba"]);
    query(&session, "INSERT INTO src_runtime VALUES (1,2,5)");
    query(&session, "REFRESH MATERIALIZED VIEW mv_runtime FAST");
    assert_eq!(
        query(&session, "SELECT id,g,minc,cnt FROM mv_runtime"),
        vec![vec!["1", "2", "5", "2"]]
    );
    let err = session
        .execute("ALTER TABLE src_runtime DROP INDEX idx_ba, ADD INDEX idx_c(v)")
        .err()
        .expect("invalid index replacement");
    assert_minmax_dependency(&err.to_string());
    assert_eq!(indexes(), ["idx_ba"]);
}

#[test]
fn mview_ddl_planner_requires_visible_leading_keys_and_count_star() {
    use astersql_planner_core::{
        BuildRefreshMaterializedViewImplement, MViewBuildOptions, RefreshImplementMode,
    };
    for (index, projection, expected) in [
        (
            "index idx_cab(v,id,g)",
            "MIN(v),COUNT(1)",
            "requires base table index whose leading columns cover all GROUP BY columns",
        ),
        (
            "index idx_ab(id,g) invisible",
            "MIN(v),COUNT(1)",
            "requires base table index whose leading columns cover all GROUP BY columns",
        ),
        (
            "index idx_ab(id,g)",
            "SUM(v),COUNT(v)",
            "requires COUNT(*) in SELECT list",
        ),
    ] {
        let (f, session) = fixture_definition(
            &format!(
                "CREATE TABLE src_runtime(id int not null,g int not null,v int not null,{index})"
            ),
            "(1,2,10)",
            "CREATE TABLE mv_runtime(id int not null,g int not null,agg int,cnt bigint not null)",
            &format!("SELECT id,g,{projection} FROM test.src_runtime GROUP BY id,g"),
        );
        let table = f.domain.table_by_name("test", "mv_runtime").unwrap();
        let (definition, _, _) = super::mview_source::definition(&session, "test", &table).unwrap();
        let error = BuildRefreshMaterializedViewImplement(
            RefreshImplementMode::Fast,
            &definition,
            MViewBuildOptions::default(),
            19,
        )
        .err()
        .expect(index);
        assert!(error.contains(expected), "{index}: {error}");
    }
}

#[test]
fn test_get_advisory_lock_commit_7981253() {
    use super::system_session::{SystemSessionCallbacks, SystemSessionPool};
    let f = Fixture::new();
    let session = ConcreteSession::new(f.domain.clone());
    session.connection_id.store(7981253, Ordering::Release);
    let events = Arc::new(Mutex::new(Vec::new()));
    let pool = SystemSessionPool::new_with_callbacks(
        f.domain.clone(),
        SystemSessionCallbacks {
            borrowed: {
                let events = events.clone();
                Arc::new(move |session| {
                    events
                        .lock()
                        .unwrap()
                        .push(("borrow", session.session_id()))
                })
            },
            returned: {
                let events = events.clone();
                Arc::new(move |id| events.lock().unwrap().push(("return", id)))
            },
            ..Default::default()
        },
    );
    session.set_advisory_session_pool(pool.clone());
    let _guard = astersql_testkit_testfailpoint::enable_value_call(
        "github.com/pingcap/tidb/pkg/session/afterGetAdvisoryLockSession",
        {
            let events = events.clone();
            move |value| {
                if let Some(id) = value.strip_prefix("7981253,") {
                    events
                        .lock()
                        .unwrap()
                        .push(("attempt", id.parse().unwrap()));
                }
            }
        },
    );
    for _ in 0..2 {
        assert_eq!(
            query(&session, "select get_lock('nested',0)"),
            vec![vec!["1"]]
        );
    }
    assert_eq!(
        query(&session, "select release_lock('nested')"),
        vec![vec!["1"]]
    );
    let id = events.lock().unwrap()[0].1;
    assert_eq!(*events.lock().unwrap(), [("borrow", id), ("attempt", id)]);
    assert_eq!(
        query(&session, "select release_all_locks()"),
        vec![vec!["1"]]
    );
    assert_eq!(
        *events.lock().unwrap(),
        [("borrow", id), ("attempt", id), ("return", id)]
    );
    pool.close();
    assert!(session.execute("select get_lock('closed',0)").is_err());
    assert_eq!(events.lock().unwrap().len(), 3);
}

#[test]
fn refresh_source_rejects_missing_records() {
    let (_f, session) = fixture();
    query(
        &session,
        "DELETE FROM mysql.tidb_mview_fast_refresh_source_info",
    );
    for mode in [
        "fast",
        "complete in place",
        "complete delta apply",
        "complete out of place",
    ] {
        let err = run(&session, mode, &mut Observer::default()).1.unwrap_err();
        assert!(
            err.to_string().contains("input log records are missing"),
            "{err}"
        );
    }
}

#[test]
fn refresh_source_baseline_recovery_and_atomicity() {
    for mode in [
        "complete delta apply",
        "complete in place",
        "complete out of place",
    ] {
        let (f, session) = fixture();
        EnableMockDDLForTest(&f.domain).unwrap();
        let sources = || {
            query(
                &session,
                "SELECT MVIEW_ID,MLOG_ID FROM mysql.tidb_mview_fast_refresh_source_info ORDER BY MVIEW_ID,MLOG_ID",
            )
        };
        let data = || query(&session, "SELECT * FROM mv_runtime ORDER BY g");
        let info = || query(&session, "SELECT * FROM mysql.tidb_mview_refresh_info");
        let original = sources();
        let id = &original[0][0];
        let log = &original[0][1];
        let before = data();
        let watermark = info();
        query(&session, "INSERT INTO src_runtime VALUES (4,3,40)");
        for logs in [
            vec!["-1"],
            vec!["0"],
            vec![log.as_str(), "-1"],
            vec![log.as_str(), "0"],
        ] {
            query(
                &session,
                "DELETE FROM mysql.tidb_mview_fast_refresh_source_info",
            );
            for value in logs {
                query(
                    &session,
                    &format!(
                        "INSERT INTO mysql.tidb_mview_fast_refresh_source_info (MVIEW_ID,MLOG_ID) VALUES ({id},{value})"
                    ),
                );
            }
            let stale = sources();
            let err = run(&session, "fast", &mut Observer::default())
                .1
                .unwrap_err();
            assert!(
                err.to_string().contains("[executor:8183]refresh materialized view test.mv_runtime fast: input log baseline has changed"),
                "{err}"
            );
            assert_eq!(data(), before);
            assert_eq!(info(), watermark);
            assert_eq!(sources(), stale);
        }
        let stale = sources();
        let fault = if mode == "complete out of place" {
            "ddl/mockMViewRefreshOutOfPlaceCutoverAfterMigrateRefreshInfoError"
        } else {
            "executor/mockRefreshMaterializedViewAfterReplaceSourceInfoError"
        };
        let inject = astersql_testkit_testfailpoint::enable(
            &format!("github.com/pingcap/tidb/pkg/{fault}"),
            "return(\"source rollback\")",
        );
        let err = run(&session, mode, &mut Observer::default()).1.unwrap_err();
        assert!(err.to_string().contains("source rollback"), "{err}");
        drop(inject);
        assert_eq!(sources(), stale);
        assert_eq!(info(), watermark);
        assert_eq!(data(), before);
        run(&session, mode, &mut Observer::default()).1.unwrap();
        let new_id = f
            .domain
            .table_by_name("test", "mv_runtime")
            .unwrap()
            .ID
            .to_string();
        assert_eq!(new_id != *id, mode == "complete out of place");
        assert_eq!(sources(), vec![vec![new_id, log.clone()]]);
        assert_eq!(data().len(), 3);
        run(&session, "fast", &mut Observer::default()).1.unwrap();
    }
}

#[test]
fn refresh_source_log_sets() {
    use astersql_util_mviewutil::refresh_source as source;
    for extra in [false, true] {
        let (_f, session) = fixture();
        if extra {
            query(
                &session,
                "DROP TABLE mysql.tidb_mview_fast_refresh_source_info",
            );
            query(
                &session,
                "CREATE TABLE mysql.tidb_mview_fast_refresh_source_info (MLOG_ID bigint not null, EXTRA int default 7, MVIEW_ID bigint not null, primary key (MVIEW_ID,MLOG_ID) nonclustered, key idx_mlog (MLOG_ID,MVIEW_ID))",
            );
        }
        let write = |s: &str| {
            super::mview_refresh::sql(&session, s)
                .map(|_| vec![])
                .map_err(|e| e.to_string())
        };
        let read = |id| source::read(id, |s| Ok(query(&session, s))).unwrap();
        query(&session, "BEGIN OPTIMISTIC");
        source::insert(1001, &[0, 10, 11], write).unwrap();
        source::insert(1002, &[10], write).unwrap();
        assert_eq!(read(1001), vec![0, 10, 11]);
        query(&session, "COMMIT");
        query(&session, "BEGIN OPTIMISTIC");
        let error = source::insert(1002, &[9, 10, 12], write)
            .and_then(|_| write("COMMIT").map(|_| ()))
            .unwrap_err();
        assert!(
            error.to_lowercase().contains("duplicate") || error.contains("1062"),
            "{error}"
        );
        query(&session, "ROLLBACK");
        assert_eq!(read(1002), vec![10]);
        source::delete(&[1001], write).unwrap();
        assert!(read(1001).is_empty());
        assert_eq!(read(1002), vec![10]);
    }
}

#[test]
fn refresh_source_drop_database() {
    let (_f, session) = fixture();
    query(&session, "DROP DATABASE test");
    for table in [
        "tidb_mview_fast_refresh_source_info",
        "tidb_mview_refresh_info",
    ] {
        assert!(query(&session, &format!("SELECT MVIEW_ID FROM mysql.{table}")).is_empty());
    }
}

#[test]
fn refresh_source_snapshot_identity_and_missing_log() {
    use super::mview_refresh::{check_baseline, snapshot_sources};
    let (f, session) = fixture();
    let id = f.domain.table_by_name("test", "mv_runtime").unwrap().ID;
    let mut base = (*f.domain.table_by_name("test", "src_runtime").unwrap()).clone();
    let current = || {
        f.domain
            .storage()
            .with_storage(|s| s.CurrentVersion("global"))
            .unwrap()
            .Ver
    };
    let original = current();
    let log = base.MaterializedViewBase.as_ref().unwrap().MLogID;
    for replacement in [log + 10000, 0] {
        base.MaterializedViewBase.as_mut().unwrap().MLogID = replacement;
        save_meta(&f, base.clone());
        let ts = current();
        let snapshot = snapshot_sources(&session, id, ts).unwrap();
        assert_eq!(snapshot[0].MLogID, replacement);
        let schema = f.domain.snapshot_info_schema(ts).unwrap();
        let err = check_baseline(&schema, id, &snapshot, &[log]).unwrap_err();
        let reason = if replacement == 0 {
            "source has no materialized view log; cannot perform FAST refresh"
        } else {
            "input log baseline has changed; run COMPLETE refresh to rebuild it"
        };
        assert_eq!(
            err.to_string(),
            format!("[executor:8183]refresh materialized view test.mv_runtime fast: {reason}")
        );
        assert!(
            astersql_util_dbterror_exeerrors::exeerrors::ErrMVRefreshLogBaselineChanged
                .Equal(Some(&err.into_shared()))
        );
        let prior = snapshot_sources(&session, id, original).unwrap();
        assert_eq!(prior[0].TableID, base.ID);
        let prior_schema = f.domain.snapshot_info_schema(original).unwrap();
        check_baseline(&prior_schema, id, &prior, &[log]).unwrap();
    }
}

#[test]
fn refresh_source_sql_lifecycle() {
    let (f, session) = super::mview_sql_ddl_test::setup(&[
        "create table t_mv_source_info (a int not null, b int not null)",
        "insert into t_mv_source_info values (1,10),(2,20)",
        "create materialized view log on t_mv_source_info (a,b)",
        "create materialized view mv_source_info (a,s,cnt) refresh fast as select a,sum(b),count(*) from t_mv_source_info group by a",
    ]);
    let target = || f.domain.table_by_name("test", "mv_source_info").unwrap().ID;
    let old = target();
    let log = f
        .domain
        .table_by_name("test", "t_mv_source_info")
        .unwrap()
        .MaterializedViewBase
        .as_ref()
        .unwrap()
        .MLogID;
    let sources = || {
        query(
            &session,
            "select MVIEW_ID,MLOG_ID from mysql.tidb_mview_fast_refresh_source_info",
        )
    };
    let data = || query(&session, "select * from mv_source_info order by a");
    let fast = "refresh materialized view mv_source_info fast";
    assert_eq!(sources(), vec![vec![old.to_string(), log.to_string()]]);
    query(&session, "insert into t_mv_source_info values (1,5)");
    query(&session, fast);
    assert_eq!(data(), vec![vec!["1", "15", "2"], vec!["2", "20", "1"]]);
    query(
        &session,
        "update mysql.tidb_mview_fast_refresh_source_info set MLOG_ID=0",
    );
    query(&session, "insert into t_mv_source_info values (2,3)");
    assert!(
        session
            .execute(fast)
            .err()
            .unwrap()
            .to_string()
            .contains("[executor:8183]refresh materialized view test.mv_source_info fast: input log baseline has changed")
    );
    assert_eq!(data(), vec![vec!["1", "15", "2"], vec!["2", "20", "1"]]);
    query(
        &session,
        "refresh materialized view mv_source_info complete delta apply",
    );
    assert_eq!(data(), vec![vec!["1", "15", "2"], vec!["2", "23", "2"]]);
    assert_eq!(sources(), vec![vec![old.to_string(), log.to_string()]]);
    query(
        &session,
        &format!("insert into mysql.tidb_mview_fast_refresh_source_info values ({old},-1)"),
    );
    assert!(
        session
            .execute(fast)
            .err()
            .unwrap()
            .to_string()
            .contains("[executor:8183]refresh materialized view test.mv_source_info fast: input log baseline has changed")
    );
    query(
        &session,
        "refresh materialized view mv_source_info complete in place",
    );
    assert_eq!(sources(), vec![vec![old.to_string(), log.to_string()]]);
    query(
        &session,
        "update mysql.tidb_mview_fast_refresh_source_info set MLOG_ID=-1",
    );
    query(
        &session,
        "refresh materialized view mv_source_info complete out of place",
    );
    assert_ne!(target(), old);
    assert_eq!(sources(), vec![vec![target().to_string(), log.to_string()]]);
    query(
        &session,
        "delete from mysql.tidb_mview_fast_refresh_source_info",
    );
    assert!(
        session
            .execute(fast)
            .err()
            .unwrap()
            .to_string()
            .contains("input log records are missing for test.mv_source_info")
    );
    query(&session, "drop materialized view mv_source_info");
    assert!(sources().is_empty());
    query(&session, "drop materialized view log on t_mv_source_info");
    assert!(f.domain.info_schema().TableByID(log).is_none());
    query(&session, "drop table t_mv_source_info");
}

#[test]
fn output_mlog_refresh() {
    for method in ["fast", "complete delta apply"] {
        let (_f, s) = super::mview_sql_ddl_test::setup(&[
            "create table src (a int not null,b int not null)",
            "insert into src values (1,10),(1,5),(2,7)",
            "create materialized view log on src (a,b)",
            "create materialized view mv (a,s,cnt) refresh fast as select a,sum(b),count(1) from src group by a",
            "create materialized view log on mv (a,s,cnt)",
        ]);
        for sql in [
            "update src set b=11 where a=1 and b=10",
            "delete from src where a=2",
            "insert into src values (3,4)",
        ] {
            query(&s, sql);
        }
        for _ in 0..2 {
            query(&s, &format!("refresh materialized view mv {method}"));
            assert_eq!(
                query(&s, "select * from mv order by a"),
                vec![vec!["1", "16", "2"], vec!["3", "4", "1"]]
            );
            assert_eq!(
                query(&s, "select * from `$mlog$mv` order by a,`_MLOG$_OLD_NEW`"),
                vec![
                    vec!["1", "15", "2", "U", "-1"],
                    vec!["1", "16", "2", "U", "1"],
                    vec!["2", "7", "1", "D", "-1"],
                    vec!["3", "4", "1", "I", "1"]
                ]
            );
        }
        if method == "fast" {
            query(&s, "update src set b=12 where a=1 and b=11");
            query(&s, "delete from src where a=3");
            query(&s, "insert into src values(4,8)");
            query(&s, "refresh materialized view mv complete delta apply");
            assert_eq!(
                query(
                    &s,
                    "select * from `$mlog$mv` order by a,`_MLOG$_DML_TYPE`,`_MLOG$_OLD_NEW`,s"
                ),
                vec![
                    vec!["1", "15", "2", "U", "-1"],
                    vec!["1", "16", "2", "U", "-1"],
                    vec!["1", "16", "2", "U", "1"],
                    vec!["1", "17", "2", "U", "1"],
                    vec!["2", "7", "1", "D", "-1"],
                    vec!["3", "4", "1", "D", "-1"],
                    vec!["3", "4", "1", "I", "1"],
                    vec!["4", "8", "1", "I", "1"]
                ]
            );
        }
        for sql in [
            "drop materialized view log on mv",
            "drop materialized view mv",
            "drop materialized view log on src",
            "drop table src",
        ] {
            query(&s, sql);
        }
    }
}

#[test]
fn output_mlog_rollback() {
    for mode in ["fast", "complete delta apply"] {
        let (_f, s) = super::mview_sql_ddl_test::setup(&[
            "create table t(a int not null,b int not null)",
            "insert into t values(1,10),(1,5)",
            "create materialized view log on t(a,b)",
            "create materialized view mv(a,s,cnt) as select a,sum(b),count(1) from t group by a",
            "create materialized view log on mv(a,s,cnt)",
            "update t set b=11 where b=10",
        ]);
        let watermark = || {
            query(
                &s,
                "select last_success_read_tso from mysql.tidb_mview_refresh_info",
            )
        };
        let before = watermark();
        let refresh = format!("refresh materialized view mv {mode}");
        let failure = astersql_testkit_testfailpoint::enable(
            "github.com/pingcap/tidb/pkg/table/tables/mockMLogWriteError",
            "return(\"mock mlog write failure\")",
        );
        let error = s.execute(&refresh).err().unwrap();
        drop(failure);
        assert!(
            error.to_string().contains("mock mlog write failure"),
            "{error}"
        );
        assert_eq!(watermark(), before);
        assert_eq!(query(&s, "select * from mv"), vec![vec!["1", "15", "2"]]);
        assert!(query(&s, "select * from `$mlog$mv`").is_empty());
        query(&s, &refresh);
        assert_eq!(query(&s, "select * from mv"), vec![vec!["1", "16", "2"]]);
        assert_eq!(
            query(&s, "select count(*) from `$mlog$mv`"),
            vec![vec!["2"]]
        );
    }
}

#[test]
fn output_mlog_null_and_minmax() {
    for mode in ["fast", "complete delta apply"] {
        for minmax in [false, true] {
            let (_f, s) = super::mview_sql_ddl_test::setup(&[
                "create table t(a int not null,b int,key(a))",
                if minmax {
                    "insert into t values (1,10),(1,20),(2,null)"
                } else {
                    "insert into t values (1,null),(2,10)"
                },
                "create materialized view log on t(a,b)",
                if minmax {
                    "create materialized view mv(a,cnt,mn,mx) as select a,count(1),min(b),max(b) from t group by a"
                } else {
                    "create materialized view mv(a,s,n,cnt) as select a,sum(b),count(b),count(1) from t group by a"
                },
                if minmax {
                    "create materialized view log on mv(a,cnt,mn,mx)"
                } else {
                    "create materialized view log on mv(a,s,n,cnt)"
                },
                if minmax {
                    "delete from t where a=1 and b=20"
                } else {
                    "update t set b=10 where a=1"
                },
                if minmax {
                    "update t set b=5 where a=2"
                } else {
                    "update t set b=null where a=2"
                },
            ]);
            query(&s, &format!("refresh materialized view mv {mode}"));
            let rows = query(&s, "select * from `$mlog$mv` order by a,`_MLOG$_OLD_NEW`");
            assert_eq!(
                rows,
                if minmax {
                    vec![
                        vec!["1", "2", "10", "20", "U", "-1"],
                        vec!["1", "1", "10", "10", "U", "1"],
                        vec!["2", "1", "<nil>", "<nil>", "U", "-1"],
                        vec!["2", "1", "5", "5", "U", "1"],
                    ]
                } else {
                    vec![
                        vec!["1", "<nil>", "0", "1", "U", "-1"],
                        vec!["1", "10", "1", "1", "U", "1"],
                        vec!["2", "10", "1", "1", "U", "-1"],
                        vec!["2", "<nil>", "0", "1", "U", "1"],
                    ]
                }
            );
        }
    }
}

thread_local! {
    static RELOAD_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FAIL_RELOAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BEFORE_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce(&ConcreteSession, i64)>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn before_schema_reload_lock(session: &ConcreteSession, required: i64) {
    RELOAD_ATTEMPTS.set(RELOAD_ATTEMPTS.get() + 1);
    if let Some(callback) = BEFORE_LOCK.take() {
        callback(session, required);
    }
}

pub(super) fn schema_reload_fault() -> SessionResult<()> {
    if FAIL_RELOAD.get() {
        return Err(SessionError::new("mock reload failed"));
    }
    Ok(())
}

fn schema_fixture() -> (Fixture, ConcreteSession) {
    super::mview_sql_ddl_test::setup(&[
        "create table t_schema (a int not null, b int not null)",
        "insert into t_schema values (1,10)",
        "create materialized view log on t_schema (a,b)",
    ])
}

fn assert_schema_rows(s: &ConcreteSession, view: &str) {
    assert_eq!(
        query(s, &format!("select * from {view} order by a")),
        [["1", "10", "1"], ["2", "20", "1"]]
    );
}

fn check_v2_schema_load(f: &Fixture, s: &ConcreteSession, fail: bool) {
    use astersql_infoschema::{NewInfoSchemaV2, NewV2Data, Table};
    let old = f.domain.info_schema();
    let version = old.SchemaMetaVersion();
    let db = old.SchemaByID(f.db).unwrap();
    let view = f.domain.table_by_name("test", "mv_schema").unwrap().ID;
    let base = f.domain.table_by_name("test", "t_schema").unwrap().ID;
    let data = NewV2Data();
    data.addDB(version, (*db).clone());
    data.add(&db, old.TableByID(view).unwrap(), version);
    let mut source = old.TableByID(base).unwrap().Meta().clone();
    if fail {
        // Leave the name index intact but make the full metadata unavailable.
        source.model_meta = None;
    }
    data.add(&db, Table::new(source.clone()), version);
    let v2 = Arc::new(NewInfoSchemaV2(data, version, 0));
    v2.EvictTable(&db.name, &source.name);
    assert!(!v2.TableIsCached(base));
    f.domain.info_cache().Upsert(v2.clone(), 0)();
    let result = super::mview_refresh::ensure_refresh_schema(s, view);
    f.domain.info_cache().Upsert(old, 0)();
    if fail {
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("failed to load related table") && err.contains("t_schema"),
            "{err}"
        );
    } else {
        result.unwrap();
        assert!(v2.TableIsCached(base));
    }
    assert_eq!(RELOAD_ATTEMPTS.get(), 0);
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshSchemaVersion() {
    for scenario in [
        "current",
        "empty_versions",
        "unrelated",
        "unrelated_fast",
        "unrelated_empty_versions",
        "mlog",
        "mlog_then_unrelated",
        "reload_failure",
        "input_mlog_columns",
        "output_mlog_columns",
        "source_oop",
        "schema_change",
        "schema_cache_miss",
        "schema_load_failure",
        "mlog_then_add_column",
        "related_empty_versions",
    ] {
        let (f, s) = schema_fixture();
        let exec = |sql: &str| {
            query(&s, sql);
        };
        exec(
            "create materialized view mv_schema (a,s,cnt) as select a,sum(b),count(1) from t_schema group by a",
        );
        exec("insert into t_schema values (2,20)");
        match scenario {
            "input_mlog_columns" => exec("alter table t_schema add column c int"),
            "output_mlog_columns" => exec("create materialized view log on mv_schema (a)"),
            "source_oop" => {
                exec("create materialized view log on mv_schema (a,s,cnt)");
                exec(
                    "create materialized view mv_child (a,s,cnt) as select a,s,count(1) from mv_schema group by a,s",
                );
            }
            _ => {}
        }
        let sql = match scenario {
            "unrelated_fast"
            | "input_mlog_columns"
            | "output_mlog_columns"
            | "mlog_then_add_column" => "refresh materialized view mv_schema fast",
            "source_oop" => "refresh materialized view mv_child complete in place",
            _ => "refresh materialized view mv_schema complete in place",
        };
        let old = f.domain.info_schema();
        let version = old.SchemaMetaVersion();
        match scenario {
            "unrelated"
            | "unrelated_fast"
            | "unrelated_empty_versions"
            | "schema_cache_miss"
            | "schema_load_failure" => {
                exec("create table schema_bump (a int)");
                exec("alter table schema_bump add column b int");
                exec("drop table schema_bump");
            }
            "mlog" | "mlog_then_unrelated" => {
                exec("create materialized view log on mv_schema (a,s,cnt)");
                if scenario == "mlog_then_unrelated" {
                    exec("create table schema_bump (a int)");
                }
            }
            "mlog_then_add_column" => {
                exec("create materialized view log on mv_schema (a)");
                let intermediate = f.domain.info_schema();
                exec("alter materialized view log on mv_schema add (s)");
                BEFORE_LOCK.set(Some(Box::new(move |session, required| {
                    assert!(required > intermediate.SchemaMetaVersion());
                    session.domain.info_cache().Upsert(intermediate, 0)();
                })));
            }
            "reload_failure" | "related_empty_versions" => {
                exec("alter table t_schema add column c int")
            }
            "input_mlog_columns" => exec("alter materialized view log on t_schema add (c)"),
            "output_mlog_columns" => exec("alter materialized view log on mv_schema add (s)"),
            "source_oop" => exec("refresh materialized view mv_schema complete out of place"),
            "schema_change" => exec("create database schema_bump"),
            "current" | "empty_versions" => {}
            _ => unreachable!(),
        }
        if scenario.ends_with("empty_versions") {
            let mut txn = f
                .domain
                .storage()
                .with_storage(|store| store.Begin(&[]))
                .unwrap();
            let mut meta = astersql_meta::TransactionMutator::new(txn.as_mut());
            meta.gen_schema_version().unwrap();
            meta.gen_schema_version().unwrap();
            txn.Commit(&kv::Context::default()).unwrap();
        }
        let committed = f.domain.info_schema().SchemaMetaVersion();
        if !matches!(scenario, "current" | "empty_versions") {
            assert!(committed > version, "{scenario}");
            f.domain.info_cache().Upsert(old, 0)();
        }
        RELOAD_ATTEMPTS.set(0);
        FAIL_RELOAD.set(!matches!(scenario, "mlog" | "mlog_then_unrelated"));
        match scenario {
            "current"
            | "empty_versions"
            | "unrelated"
            | "unrelated_fast"
            | "unrelated_empty_versions"
            | "schema_cache_miss"
            | "schema_load_failure" => {
                if scenario.starts_with("schema_") {
                    check_v2_schema_load(&f, &s, scenario == "schema_load_failure");
                }
                exec(sql);
                assert_eq!(RELOAD_ATTEMPTS.get(), 0, "{scenario}");
            }
            "mlog" | "mlog_then_unrelated" => {
                let err = s.execute(sql).err().expect(scenario).to_string();
                assert!(err.contains("with a materialized view log"), "{err}");
                assert!(f.domain.info_schema().SchemaMetaVersion() >= committed);
                assert_eq!(query(&s, "select * from mv_schema"), [["1", "10", "1"]]);
                continue;
            }
            _ => {
                let err = s.execute(sql).err().expect(scenario).to_string();
                assert!(err.contains("mock reload failed"), "{scenario}: {err}");
                FAIL_RELOAD.set(false);
                exec(sql);
                assert!(f.domain.info_schema().SchemaMetaVersion() >= committed);
            }
        }
        FAIL_RELOAD.set(false);
        assert_schema_rows(&s, "mv_schema");
        if scenario == "source_oop" {
            assert_schema_rows(&s, "mv_child");
        }
        if scenario == "mlog_then_add_column" {
            assert_eq!(
                query(&s, "select a,s from `$mlog$mv_schema`"),
                [["2", "20"]]
            );
        }
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshSchemaReloadConcurrent() {
    const COUNT: usize = 10;
    let (f, s) = schema_fixture();
    for i in 0..COUNT {
        query(
            &s,
            &format!(
                "create materialized view mv_schema_{i} (a,s,cnt) as select a,sum(b),count(1) from t_schema group by a"
            ),
        );
    }
    query(&s, "insert into t_schema values (2,20)");
    let old = f.domain.info_schema();
    query(&s, "alter table t_schema add column c int");
    let required = f.domain.info_schema().SchemaMetaVersion();
    assert!(required > old.SchemaMetaVersion());
    f.domain.info_cache().Upsert(old, 0)();
    let before = f.domain.schema_reload_count();
    let (waiting, versions) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let mut resume = Vec::new();
        for i in 0..COUNT {
            let domain = f.domain.clone();
            let waiting = waiting.clone();
            let (release, gate) = std::sync::mpsc::channel();
            resume.push(release);
            scope.spawn(move || {
                let session = ConcreteSession::new(domain);
                query(&session, "use test");
                query(&session, "set tidb_mview_enable=on");
                BEFORE_LOCK.set(Some(Box::new(move |_, version| {
                    waiting.send(version).unwrap();
                    gate.recv_timeout(Duration::from_secs(15)).unwrap();
                })));
                query(
                    &session,
                    &format!("refresh materialized view mv_schema_{i} fast"),
                );
            });
        }
        drop(waiting);
        for _ in 0..COUNT {
            assert_eq!(
                versions.recv_timeout(Duration::from_secs(15)).unwrap(),
                required
            );
        }
        for release in resume {
            release.send(()).unwrap();
        }
    });
    assert!(f.domain.info_schema().SchemaMetaVersion() >= required);
    assert_eq!(f.domain.schema_reload_count(), before + 1);
    for i in 0..COUNT {
        assert_schema_rows(&s, &format!("mv_schema_{i}"));
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshSchemaVersion_diff_options() {
    use super::mview_refresh::refresh_schema_diff_affects_tables;
    use astersql_infoschema::builder::AffectedOption;
    use astersql_infoschema_issyncer::{ActionType, SchemaDiff};
    let ids = std::collections::HashSet::from([42]);
    let affects = |diff: &SchemaDiff| refresh_schema_diff_affects_tables(diff, &ids);
    let mut diff = SchemaDiff::default();
    assert!(affects(&diff));
    diff.Type = ActionType::from_code(astersql_meta_model::group_3::ACTION_CREATE_TABLES);
    diff.AffectedOptions.push(AffectedOption {
        table_id: 17,
        ..Default::default()
    });
    assert!(!affects(&diff));
    diff.AffectedOptions[0].old_table_id = 42;
    assert!(affects(&diff));
    diff.AffectedOptions[0].old_table_id = 0;
    diff.AffectedOptions[0].table_id = 42;
    assert!(affects(&diff));
    diff.AffectedOptions.clear();
    diff.TableID = 17;
    diff.OldTableID = 42;
    assert!(affects(&diff));
    diff.OldTableID = 0;
    assert!(!affects(&diff));
    diff.ReadTableFromMeta = true;
    assert!(affects(&diff));
    diff.ReadTableFromMeta = false;
    diff.RegenerateSchemaMap = true;
    assert!(affects(&diff));
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshSchemaVersion_gap_threshold() {
    use astersql_infoschema_issyncer::LoadSchemaDiffVersionGapThreshold;
    let (f, s) = schema_fixture();
    query(
        &s,
        "create materialized view mv_schema (a,s,cnt) as select a,sum(b),count(1) from t_schema group by a",
    );
    let id = f.domain.table_by_name("test", "mv_schema").unwrap().ID;
    let old = f.domain.info_schema();
    let latest = old.SchemaMetaVersion() + LoadSchemaDiffVersionGapThreshold;
    query(&s, "create table schema_bump (a int)");
    let committed = f.domain.info_schema().SchemaMetaVersion();
    f.domain.info_cache().Upsert(old, 0)();
    let mut txn = f
        .domain
        .storage()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    // Reserve the gap in one write and leave the last two versions empty.
    txn.Set(
        astersql_meta::transaction_meta_string_key(b"SchemaVersionKey"),
        latest.to_string().into_bytes(),
    )
    .unwrap();
    let raw =
        serde_json::to_vec(&serde_json::json!({"version":latest-2, "type":3, "table_id":id+100}))
            .unwrap();
    txn.Set(
        astersql_meta::transaction_meta_string_key(format!("Diff:{}", latest - 2).as_bytes()),
        raw,
    )
    .unwrap();
    txn.Commit(&kv::Context::default()).unwrap();
    assert!(committed < latest - 2);
    BEFORE_LOCK.set(Some(Box::new(move |_, required| {
        assert_eq!(required, latest - 2)
    })));
    FAIL_RELOAD.set(true);
    let err = super::mview_refresh::ensure_refresh_schema(&s, id).unwrap_err();
    FAIL_RELOAD.set(false);
    assert!(err.to_string().contains("mock reload failed"));
    assert!(BEFORE_LOCK.take().is_none());
}

#[test]
fn output_mlog_conflicts_with_active_refresh() {
    struct TryCreate(ConcreteSession, Option<String>);
    const CREATE: &str = "create materialized view log on mv_runtime(g,s,cnt)";
    impl StepObserver for TryCreate {
        fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {
            if self.1.is_none() {
                self.1 = Some(
                    self.0
                        .execute(CREATE)
                        .err()
                        .expect("refresh must exclude CREATE")
                        .to_string(),
                );
            }
        }
        fn on_step_end(&mut self, _: &ObserveStep, _: SystemTime, _: Option<&str>) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
    }
    for mode in [
        "fast",
        "complete delta apply",
        "complete in place",
        "complete out of place",
    ] {
        for rollback in [false, true] {
            let (f, s) = super::mview_sql_ddl_test::setup(&[
                "create table src(g int not null,b int not null)",
                "create materialized view log on src(g,b)",
                "create materialized view mv_runtime(g,s,cnt) as select g,sum(b),count(1) from src group by g",
                "insert into src values (1,10)",
            ]);
            let other = ConcreteSession::new(f.domain.clone());
            query(&other, "use test");
            query(&other, "set tidb_mview_enable=on");
            let mut observer = TryCreate(other, None);
            let fault=rollback.then(||astersql_testkit_testfailpoint::enable(
              if mode=="complete out of place"{"github.com/pingcap/tidb/pkg/executor/mockRefreshMaterializedViewOutOfPlaceBuildErrorAfterLoadShadow"}else{"github.com/pingcap/tidb/pkg/executor/mockRefreshMaterializedViewErrorAfterDataChanges"},
              "return(\"rollback refresh for lock test\")"));
            let (_, result) = run(&s, mode, &mut observer);
            drop(fault);
            let error = observer.1.unwrap();
            assert!(error.contains("[executor:8182]materialized view advisory lock conflict: cannot create materialized view log on test.mv_runtime: materialized view refresh is running"), "{mode}: {error}");
            if rollback {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("rollback refresh for lock test")
                );
            } else {
                result.unwrap();
            }
            query(&s, CREATE);
        }
    }
}

static MLOG_ADD_CASE: Mutex<()> = Mutex::new(());

fn mlog_add_fixture() -> (Fixture, ConcreteSession, String) {
    let (f, session) = super::mview_sql_ddl_test::setup(&[
        "create table src_add(a int not null,b int not null)",
        "insert into src_add values (1,10)",
        "create materialized view log on src_add(a,b)",
        "create materialized view mv_runtime(a,s,cnt) refresh fast as select a,sum(b),count(1) from src_add group by a",
        "create materialized view log on mv_runtime(a)",
        "insert into src_add values (2,20)",
    ]);
    let mv = f.domain.table_by_name("test", "mv_runtime").unwrap();
    let lock = astersql_util_mviewutil::refresh_advisory_lock_name(f.db, mv.ID);
    (f, session, lock)
}

fn mlog_control(f: &Fixture) -> ConcreteSession {
    let control = ConcreteSession::new(f.domain.clone());
    query(&control, "use test");
    query(&control, "set tidb_mview_enable=on");
    control
}

struct DuringRefresh<F>(Option<F>);
impl<F: FnOnce()> StepObserver for DuringRefresh<F> {
    fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {
        if let Some(action) = self.0.take() {
            action();
        }
    }
    fn on_step_end(&mut self, _: &ObserveStep, _: SystemTime, _: Option<&str>) {}
    fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {}
}

#[test]
#[allow(non_snake_case)]
fn TestAlterMaterializedViewLogAddColumnRefreshConflict() {
    let _serial = MLOG_ADD_CASE.lock().unwrap();
    for mode in ["fast", "complete delta apply", "complete out of place"] {
        for columns in ["s", "s,cnt"] {
            let (f, s, lock) = mlog_add_fixture();
            let other = mlog_control(&f);
            let alter = format!("alter materialized view log on mv_runtime add column ({columns})");
            let conflict = || {
                let err = other.execute(&alter).err().unwrap().to_string();
                assert!(
                    err.contains("8182") && err.contains("materialized view refresh is running"),
                    "{err}"
                );
                let log = f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap();
                assert_eq!(log.Columns.len(), 3);
                assert_eq!(
                    log.MaterializedViewLog.as_ref().unwrap().Columns,
                    [ast::NewCIStr("a")]
                );
                assert_eq!(
                    f.reader()
                        .get_table(f.db, log.ID)
                        .unwrap()
                        .unwrap()
                        .Columns
                        .len(),
                    3
                );
                let jobs = RUNTIME_DDL_JOBS.lock().unwrap();
                let job = jobs
                    .history
                    .iter()
                    .rev()
                    .find(|j| {
                        j.domain_id == Arc::as_ptr(&f.domain) as usize
                            && j.table == "$mlog$mv_runtime"
                    })
                    .unwrap();
                assert_eq!(job.state, "cancelled");
            };
            if mode == "complete out of place" {
                // The existing OOP cutover rejects public output logs. Hold
                // its actual advisory lock across the competing SQL instead.
                assert_eq!(
                    query(&s, &format!("select get_lock('{lock}',1)"))[0][0],
                    "1"
                );
                conflict();
                assert_eq!(
                    query(&s, &format!("select release_lock('{lock}')"))[0][0],
                    "1"
                );
            } else {
                let mut observer = DuringRefresh(Some(conflict));
                run(&s, mode, &mut observer).1.unwrap();
                assert!(observer.0.is_none());
            }
            query(&other, &alter);
            query(&s, "insert into src_add values (3,30)");
            query(&s, "refresh materialized view mv_runtime fast");
            assert_eq!(
                query(&s, "select a,s from `$mlog$mv_runtime` where a=3"),
                vec![vec!["3", "30"]]
            );
            query(&s, "update src_add set b=31 where a=3");
            query(&s, "refresh materialized view mv_runtime fast");
            assert_eq!(
                query(
                    &s,
                    "select s from `$mlog$mv_runtime` where a=3 and `_MLOG$_DML_TYPE`='U' order by s"
                ),
                vec![vec!["30"], vec!["31"]]
            );
        }
    }
}

#[test]
#[allow(non_snake_case)]
fn TestAlterMaterializedViewLogAddColumnRefreshLockLifetime() {
    let _serial = MLOG_ADD_CASE.lock().unwrap();
    use astersql_testkit_testfailpoint::enable_value_call;
    for columns in ["s", "s,cnt"] {
        for rollback in [false, true] {
            let (f, s, lock) = mlog_add_fixture();
            let domain = f.domain.clone();
            let cancel = rollback.then(|| {
                enable_value_call(
                    "github.com/pingcap/tidb/pkg/ddl/afterWaitSchemaSynced",
                    move |raw| {
                        let Ok(job) = serde_json::from_str::<serde_json::Value>(raw) else {
                            return;
                        };
                        if job["table"] == "$mlog$mv_runtime" {
                            query(
                                &ConcreteSession::new(domain.clone()),
                                &format!("admin cancel ddl jobs {}", job["id"]),
                            );
                        }
                    },
                )
            });
            let domain = f.domain.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let sync = enable_value_call(
                "github.com/pingcap/tidb/pkg/ddl/beforeWaitSchemaSynced",
                move |name| {
                    if name != "$mlog$mv_runtime" {
                        return;
                    }
                    let other = ConcreteSession::new(domain.clone());
                    query(&other, "use test");
                    query(&other, "set tidb_mview_enable=on");
                    let err = other
                        .execute("refresh materialized view mv_runtime fast")
                        .err()
                        .unwrap();
                    tx.send(err.to_string()).unwrap();
                },
            );
            let result = s.execute(&format!(
                "alter materialized view log on mv_runtime add column ({columns})"
            ));
            drop((cancel, sync));
            let err = rx.try_recv().unwrap();
            assert!(err.contains("8182"), "{err}");
            if rollback {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("Cancelled DDL job")
                );
            } else {
                result.unwrap();
            }
            let log = f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap();
            assert_eq!(
                log.Columns.len(),
                3 + if rollback {
                    0
                } else {
                    columns.split(',').count()
                }
            );
            assert_eq!(
                query(&s, &format!("select get_lock('{lock}',1)"))[0][0],
                "1"
            );
            assert_eq!(
                query(&s, &format!("select release_lock('{lock}')"))[0][0],
                "1"
            );
            query(&s, "refresh materialized view mv_runtime fast");
        }
    }
}

fn assert_intermediate_mlog_rejected(s: &ConcreteSession, lock: &str) {
    let err = s
        .execute("refresh materialized view mv_runtime complete out of place")
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains("8182") && err.contains("materialized view log schema change is in progress"),
        "{err}"
    );
    // A second owner must be able to acquire the lock, not just re-enter it.
    let probe = ConcreteSession::new(s.domain.clone());
    probe
        .connection_id
        .store(71234, std::sync::atomic::Ordering::Release);
    assert_eq!(
        query(&probe, &format!("select get_lock('{lock}',1)"))[0][0],
        "1"
    );
    assert_eq!(
        query(&probe, &format!("select release_lock('{lock}')"))[0][0],
        "1"
    );
    assert_eq!(
        query(
            s,
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='test' AND table_name LIKE '__mv_shadow_%'"
        )[0][0],
        "0"
    );
}

#[test]
#[allow(non_snake_case)]
fn TestAlterMaterializedViewLogAddColumnPausedRejectsOutOfPlaceRefresh() {
    use astersql_meta_model::{StateDeleteOnly, StateWriteOnly, StateWriteReorganization};
    use astersql_testkit_testfailpoint::enable_value_call;
    use std::sync::mpsc;
    let _serial = MLOG_ADD_CASE.lock().unwrap();
    let timeout = Duration::from_secs(15);
    for (columns, state, started, mode) in [
        ("s", StateDeleteOnly, 1, "fast"),
        ("s", StateWriteOnly, 1, "complete delta apply"),
        ("s", StateWriteReorganization, 1, "fast"),
        ("s,cnt", StateWriteReorganization, 2, "fast"),
        ("s,cnt", StateWriteReorganization, 2, "complete delta apply"),
        ("s,cnt", StateWriteReorganization, 1, "fast"),
        ("s,cnt", StateWriteReorganization, 1, "complete delta apply"),
    ] {
        let (f, s, lock) = mlog_add_fixture();
        let control = mlog_control(&f);
        let domain = f.domain.clone();
        let (paused, ready) = mpsc::channel();
        let pause = enable_value_call(
            "github.com/pingcap/tidb/pkg/ddl/afterMLogColumnState",
            move |raw| {
                let job: serde_json::Value = serde_json::from_str(raw).unwrap();
                let subs = job["subjobs"].as_array().unwrap();
                if job["table"] == "$mlog$mv_runtime"
                    // This hook runs after the column transition, never at the
                    // initial analyze-only publication. For the multi-column
                    // pause, wait until every started subjob has reached it.
                    && subs.len() == started
                    && subs.iter().all(|sub| sub[1] == serde_json::json!(state))
                {
                    let id = job["id"].as_i64().unwrap();
                    query(
                        &ConcreteSession::new(domain.clone()),
                        &format!("admin pause ddl jobs {id}"),
                    );
                    paused.send(id).unwrap();
                }
            },
        );
        let domain = f.domain.clone();
        let (done, finished) = mpsc::channel();
        let ddl = std::thread::spawn(move || {
            let session = ConcreteSession::new(domain);
            query(&session, "use test");
            query(&session, "set tidb_mview_enable=on");
            let result = session.execute(&format!(
                "alter materialized view log on mv_runtime add column ({columns})"
            ));
            let _ = done.send(result.map(|_| ()).map_err(|e| e.to_string()));
        });
        let id = ready.recv_timeout(timeout).unwrap();
        drop(pause);
        struct Resume<'a>(&'a ConcreteSession, i64);
        impl Drop for Resume<'_> {
            fn drop(&mut self) {
                let _ = self.0.execute(&format!("admin resume ddl jobs {}", self.1));
            }
        }
        let cleanup = Resume(&control, id);
        let key = (runtime_domain_id(&f.domain), lock.clone());
        let deadline = std::time::Instant::now() + timeout;
        while super::system_query::RUNTIME_USER_LOCKS
            .lock()
            .unwrap()
            .contains_key(&key)
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_intermediate_mlog_rejected(&control, &lock);
        let (wait, observed) = mpsc::channel();
        let hook = enable_value_call(
            "github.com/pingcap/tidb/pkg/ddl/mlogAddColumnRefreshLockWait",
            move |value| {
                if value == id.to_string() {
                    let jobs = RUNTIME_DDL_JOBS.lock().unwrap();
                    let job = &jobs.active[&id];
                    let _ = wait.send((job.state.clone(), job.detail.clone(), job.cancelled));
                }
            },
        );
        let mut observer = DuringRefresh(Some(|| {
            query(&control, &format!("admin resume ddl jobs {id}"));
            for _ in 0..3 {
                let (state, detail, cancelled) = observed.recv_timeout(timeout).unwrap();
                assert_eq!(state, "running");
                assert!(detail.contains("8182") && !cancelled);
                assert!(finished.try_recv().is_err());
            }
        }));
        run(&s, mode, &mut observer).1.unwrap();
        assert!(observer.0.is_none());
        drop((cleanup, hook));
        finished.recv_timeout(timeout).unwrap().unwrap();
        ddl.join().unwrap();
        let log = f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap();
        assert!(
            log.Columns
                .iter()
                .all(|c| c.State == astersql_meta_model::StatePublic)
        );
        assert_eq!(log.Columns.len(), 3 + columns.split(',').count());
        let mv = f.domain.table_by_name("test", "mv_runtime").unwrap();
        super::mview_refresh::check_out_of_place_mlog_schema(
            &s,
            f.domain.info_schema(),
            &mv,
            "test",
        )
        .unwrap();
        assert_eq!(
            query(&s, "select * from mv_runtime order by a"),
            vec![vec!["1", "10", "1"], vec!["2", "20", "1"]]
        );
    }
}

#[test]
fn test_execute_refresh_materialized_view_commit_357915c() {
    let _serial = MLOG_ADD_CASE.lock().unwrap();
    let (f, s, lock) = mlog_add_fixture();
    let old = f.domain.info_schema();
    let mut mv = (*f.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    let check = |table: &astersql_meta_model::TableInfo| {
        super::mview_refresh::check_out_of_place_mlog_schema(&s, old.clone(), table, "test")
    };
    check(&mv).unwrap();
    mv.MaterializedViewBase.as_mut().unwrap().MLogID = i64::MAX;
    let missing = check(&mv).unwrap_err().to_string();
    assert!(missing.contains("1146") && missing.contains("$mlog$mv_runtime"));
    mv.MaterializedViewBase.as_mut().unwrap().MLogID = 0;
    check(&mv).unwrap();
    mv.MaterializedViewBase = None;
    check(&mv).unwrap();
    let mut log = (*f.domain.table_by_name("test", "$mlog$mv_runtime").unwrap()).clone();
    let mut pending = log.Columns[0].clone();
    pending.Name = ast::NewCIStr("s");
    pending.ID = log.MaxColumnID + 1;
    log.MaxColumnID = pending.ID;
    pending.Offset = log.Columns.len() as isize;
    pending.State = astersql_meta_model::StateWriteReorganization;
    log.Columns.push(pending);
    save_meta(&f, log);
    let version = old.SchemaMetaVersion();
    f.domain.info_cache().Upsert(old, 0)();
    assert_intermediate_mlog_rejected(&s, &lock);
    assert!(f.domain.info_schema().SchemaMetaVersion() > version);
}

#[test]
fn test_create_unique_index_on_materialized_view_hypo() {
    let (_fixture, session) = fixture();
    for (name, table, keys) in [
        ("idx_mv_hypo_expr", "mv_runtime", "(cnt + 1)"),
        ("idx_mv_hypo", "mv_runtime", "cnt"),
        ("idx_base_hypo_expr", "src_runtime", "(v + 1)"),
    ] {
        query(
            &session,
            &format!("create index {name} type hypo on {table} ({keys})"),
        );
        query(&session, &format!("drop hypo index {name} on {table}"));
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMDLInternalSessionMViewRefreshBlocksDDL() {
    use astersql_session_sessmgr::{
        InfoSchemaCoordinator, InternalSession, TransactionMDL, mdldef::JobMDL,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Registry(Mutex<Vec<InternalSession>>);
    impl InfoSchemaCoordinator for Registry {
        fn StoreInternalSession(&self, handle: InternalSession) {
            self.0.lock().unwrap().push(handle);
        }
        fn DeleteInternalSession(&self, handle: &InternalSession) {
            self.0
                .lock()
                .unwrap()
                .retain(|entry| !Arc::ptr_eq(entry, handle));
        }
        fn ContainsInternalSession(&self, handle: &InternalSession) -> bool {
            self.0
                .lock()
                .unwrap()
                .iter()
                .any(|entry| Arc::ptr_eq(entry, handle))
        }
        fn InternalSessionCount(&self) -> isize {
            self.0.lock().unwrap().len() as isize
        }
        fn CheckOldRunningTxn(&self, jobs: &mut HashMap<i64, Arc<JobMDL>>) {
            let sessions = self.0.lock().unwrap().clone();
            for session in sessions {
                session
                    .downcast_ref::<TransactionMDL>()
                    .unwrap()
                    .check_jobs(jobs);
            }
        }
        fn KillNonFlashbackClusterConn(&self) {}
    }
    struct Probe {
        registry: Arc<dyn InfoSchemaCoordinator>,
        job: Arc<JobMDL>,
        held: bool,
    }
    impl Probe {
        fn blocked(&self) -> bool {
            let mut jobs = HashMap::from([(1, self.job.clone())]);
            self.registry.CheckOldRunningTxn(&mut jobs);
            jobs.is_empty()
        }
    }
    impl StepObserver for Probe {
        fn on_step_start(&mut self, _: &ObserveStep, _: SystemTime) {}
        fn on_step_end(&mut self, _: &ObserveStep, _: SystemTime, _: Option<&str>) {}
        fn on_step_plan_rows(&mut self, _: &ObserveStep, _: Vec<Vec<String>>) {
            assert!(self.blocked());
            assert!(
                self.blocked(),
                "checking a job must not release the refresh lock"
            );
            self.held = true;
        }
    }
    let _restore = super::normal_ddl_test::barrier_set_mdl(true);
    let (f, session) = fixture();
    let registry: Arc<dyn InfoSchemaCoordinator> = Arc::new(Registry::default());
    f.domain.set_schema_coordinator(Arc::downgrade(&registry));
    let view = f.domain.table_by_name("test", "mv_runtime").unwrap();
    let mut probe = Probe {
        registry,
        held: false,
        job: Arc::new(JobMDL {
            ver: f.domain.info_schema().SchemaMetaVersion() + 1,
            table_ids: [view.ID].into_iter().collect(),
        }),
    };
    query(&session, "INSERT INTO src_runtime VALUES (4,2,10)");
    run(&session, "fast", &mut probe).1.unwrap();
    assert!(probe.held);
    assert!(!probe.blocked());
    assert_eq!(probe.registry.InternalSessionCount(), 0);
    query(&session, "CREATE INDEX idx_s ON mv_runtime(s)");
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![vec!["1", "30", "2"], vec!["2", "40", "2"]]
    );
}
