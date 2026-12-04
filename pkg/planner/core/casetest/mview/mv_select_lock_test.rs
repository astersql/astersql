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

use astersql_session::runtime::ConcreteSession;
use astersql_testkit::{
    Rows, TestKit,
    mockstore::{AnalyzeStatsStore, CreateMockStoreAndDomain},
};
use std::sync::Arc;

fn lock_fixture() -> (Arc<AnalyzeStatsStore>, Arc<astersql_domain::Domain>) {
    let (store, domain) = CreateMockStoreAndDomain();
    let session = ConcreteSession::new(domain.clone());
    let definition = "select a, sum(b), count(1) from t_lock group by a";
    for sql in [
        "use test",
        "set tidb_mview_enable = on",
        "create table t_lock (a int primary key, b int not null)",
        "create materialized view log on t_lock (a, b) purge next date_add(now(), interval 1 hour)",
        "insert into t_lock values (1, 10), (2, 20)",
        "create table mv_lock (a int primary key, s decimal(65,0), cnt bigint not null)",
    ] {
        query(&session, sql);
    }
    query(&session, &format!("insert into mv_lock {definition}"));

    // Use the persistent catalog fixture for CREATE MATERIALIZED VIEW while
    // executing all the locking SQL against the normal session and KV store.
    let mut view = (*domain.table_by_name("test", "mv_lock").unwrap()).clone();
    let mut base = (*domain.table_by_name("test", "t_lock").unwrap()).clone();
    let mut log = (*domain.table_by_name("test", "$mlog$t_lock").unwrap()).clone();
    view.MaterializedView = Some(astersql_meta_model::MaterializedViewInfo {
        BaseTableIDs: vec![base.ID],
        SQLContent: definition.to_owned(),
        RefreshMethod: "FAST".into(),
        ..Default::default()
    });
    base.MaterializedViewBase
        .as_mut()
        .unwrap()
        .MViewIDs
        .push(view.ID);
    log.MaterializedViewLog
        .as_mut()
        .unwrap()
        .DependentMViewIDs
        .push(view.ID);
    let database_id = domain
        .info_schema()
        .AllSchemas()
        .into_iter()
        .find(|schema| schema.name.lower == "test")
        .unwrap()
        .id;
    let mut txn = domain
        .storage()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    let mut meta = astersql_meta::TransactionMutator::new(txn.as_mut());
    for table in [&mut base, &mut view, &mut log] {
        meta.update_table(database_id, table).unwrap();
    }
    let version = meta.gen_schema_version().unwrap();
    meta.set_table_schema_diff(
        &astersql_meta_model::group_3::Job {
            schema_id: database_id,
            table_id: view.ID,
            ..Default::default()
        },
        version,
    )
    .unwrap();
    txn.Commit(&Default::default()).unwrap();
    domain.force_full_reload_for_test().unwrap();
    (store, domain)
}

#[test]
#[allow(non_snake_case)]
fn TestMViewSelectLock() {
    let (store, _) = lock_fixture();
    let mut tk = TestKit::new(store.clone());
    for sql in [
        "use test",
        "set tidb_mview_enable = on",
        "set tidb_enable_noop_functions = on",
        "set tidb_enable_shared_lock_promotion = off",
    ] {
        tk.MustExec(sql, Vec::new());
    }

    for (table, key) in [("mv_lock", "a"), ("`$mlog$t_lock`", "_tidb_rowid")] {
        let scan = format!("select * from {table}");
        let point = format!("{scan} where {key} = 1");
        let batch = format!("{scan} where {key} in (1, 2)");
        let alias = format!("select m.* from {table} m where m.{key} = 1");
        if key == "a" {
            for (sql, operator) in [(&point, "Point_Get"), (&batch, "Batch_Point_Get")] {
                let explained =
                    tk.MustQuery(&format!("explain format = 'brief' {sql}"), Vec::new());
                assert!(
                    explained.Rows().iter().any(|row| row[0].contains(operator)),
                    "{sql}: {:?}",
                    explained.Rows()
                );
            }
        }
        for lock in [
            "for update",
            "for update nowait",
            "for update wait 1",
            "for share",
            "for share nowait",
            "lock in share mode",
        ] {
            for access in [&scan, &point, &batch, &alias] {
                let sql = format!("{access} {lock}");
                tk.MustContainErrMsg(&sql, "[planner:1288]");
            }
        }
        // The relational executor can read the log by hidden row ID. Its
        // EXPLAIN implementation currently lacks that column's plan shape.
        tk.MustQuery(
            &format!("select a from {table} where {key} = 1"),
            Vec::new(),
        )
        .Check(Rows(&["1"]));
        tk.MustQuery(
            &format!("select a from {table} where {key} in (1, 2)"),
            Vec::new(),
        )
        .Sort()
        .Check(Rows(&["1", "2"]));
        tk.MustExec("begin pessimistic", Vec::new());
        let join = format!("select n.a from t_lock n join {table} m on n.a = m.a");
        for of in ["", " of m", " of n, m"] {
            tk.MustContainErrMsg(&format!("{join} for update{of}"), "[planner:1288]");
        }
        tk.MustContainErrMsg(
            &format!("{join} for update of m, missing"),
            "[planner:1109]",
        );
        tk.MustQuery(&format!("{join} for update of n"), Vec::new())
            .Sort()
            .Check(Rows(&["1", "2"]));
        for (sql, rejected) in [
            (
                format!(
                    "select n.a from t_lock n join (select a from {table}) d on n.a = d.a for update"
                ),
                false,
            ),
            (
                format!(
                    "select n.a from t_lock n join (select a from {table}) d on n.a = d.a for update of n"
                ),
                false,
            ),
            (
                format!(
                    "with d as (select a from {table}) select n.a from t_lock n join d on n.a = d.a for update"
                ),
                false,
            ),
            (
                format!(
                    "with d as (select a from {table}) select n.a from t_lock n join d on n.a = d.a for update of d"
                ),
                false,
            ),
            (
                format!("with d as (select a from {table}) select d.a from d for update of d"),
                false,
            ),
            (
                format!(
                    "with d as (select a from t_lock) select m.a from {table} m join d on m.a = d.a for update of d"
                ),
                true,
            ),
            (
                format!(
                    "with d as (select a from t_lock) select m.a from {table} m join d c on m.a = c.a for update of c"
                ),
                true,
            ),
            (
                format!(
                    "with d as (select a from t_lock) select n.a from t_lock n join {table} m on n.a = m.a join d on n.a = d.a for update of d, n"
                ),
                false,
            ),
            (
                format!("select d.a from (select a from {table}) d for update"),
                false,
            ),
            (
                format!(
                    "select n.a from t_lock n join (select a from {table} for update) d on n.a = d.a"
                ),
                true,
            ),
            (
                format!(
                    "select n.a from t_lock n join (select a from {table} for update) d on n.a = d.a for update of n"
                ),
                true,
            ),
            (
                format!(
                    "with d as (select a from {table} for update) select n.a from t_lock n join d on n.a = d.a for update of n"
                ),
                true,
            ),
        ] {
            if rejected {
                tk.MustContainErrMsg(&sql, "[planner:1288]");
            } else {
                tk.MustQuery(&sql, Vec::new())
                    .Sort()
                    .Check(Rows(&["1", "2"]));
            }
        }
        tk.MustContainErrMsg(&format!("{point} for update"), "[planner:1288]");
        tk.MustContainErrMsg(&format!("{batch} for update"), "[planner:1288]");
        tk.MustQuery("select * from t_lock where a = 1 for update", Vec::new())
            .Check(Rows(&["1 10"]));
        tk.MustExec("rollback", Vec::new());

        tk.MustExec("set tidb_enable_shared_lock_promotion = on", Vec::new());
        for lock in ["for share", "for share nowait", "lock in share mode"] {
            tk.MustContainErrMsg(&format!("{point} {lock}"), "[planner:1288]");
        }
        tk.MustExec("set tidb_enable_shared_lock_promotion = off", Vec::new());
        tk.MustContainErrMsg(
            &format!("prepare lock_stmt from '{scan} where {key} = ? for update'"),
            "[planner:1288]",
        );
    }

    tk.MustExec("create table t_lock_right (a int primary key)", Vec::new());
    tk.MustExec("insert into t_lock_right values (1), (2)", Vec::new());
    tk.MustExec("set tidb_enable_prepared_plan_cache = on", Vec::new());
    tk.MustExec("set @p = 0", Vec::new());
    let mut probe = TestKit::new(store);
    probe.MustExec("use test", Vec::new());
    for (of, expected) in [
        (" of t_lock", [true, false]),
        (" of t_lock_right", [false, true]),
        ("", [true, true]),
    ] {
        tk.MustExec(&format!("prepare lock_targets from 'select /*+ USE_PLAN_CACHE() */ t_lock.a, t_lock_right.a from t_lock join t_lock_right on t_lock.a = t_lock_right.a where t_lock.a > ? for update{of}'"), Vec::new());
        for execution in 0..3 {
            tk.MustExec("begin pessimistic", Vec::new());
            tk.MustQuery("execute lock_targets using @p", Vec::new())
                .Sort()
                .Check(Rows(&["1 1", "2 2"]));
            tk.MustQuery("select @@last_plan_from_cache", Vec::new())
                .Check(Rows(&[if execution == 0 { "0" } else { "1" }]));
            for (table, locked) in ["t_lock", "t_lock_right"].into_iter().zip(expected) {
                probe.MustExec("begin pessimistic", Vec::new());
                let sql = format!("select a from {table} for update nowait");
                if locked {
                    probe.MustContainErrMsg(&sql, "[tikv:3572]");
                } else {
                    probe
                        .MustQuery(&sql, Vec::new())
                        .Sort()
                        .Check(Rows(&["1", "2"]));
                }
                probe.MustExec("rollback", Vec::new());
            }
            tk.MustExec("rollback", Vec::new());
        }
    }
}

fn query(session: &ConcreteSession, sql: &str) -> Vec<Vec<String>> {
    let Some(mut result) = session
        .execute(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .pop()
    else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    while let Some(row) = result.next_row().unwrap() {
        rows.push(row);
    }
    result.close().unwrap();
    rows
}

#[test]
#[allow(non_snake_case)]
fn TestMViewSelectLockMaintenanceAndCache() {
    let (_store, domain) = lock_fixture();
    let session = ConcreteSession::new(domain.clone());
    for sql in ["use test", "set tidb_mview_enable=on"] {
        query(&session, sql);
    }
    let probe = ConcreteSession::new(domain.clone());
    probe.SetInRestrictedSQL(true);
    probe.SetInMViewMaintenance(true);
    query(&probe, "use test");
    query(&session, "set tidb_enable_prepared_plan_cache=on");
    query(&session, "set @p = 0");
    for (table, key) in [("mv_lock", "a"), ("`$mlog$t_lock`", "_tidb_rowid")] {
        let prepared = format!("select * from {table} where {key} = ? for update");
        assert!(
            session
                .prepare_protocol_statement(&prepared)
                .unwrap_err()
                .to_string()
                .contains("[planner:1288]")
        );
        let statement = format!("select * from {table} for update");
        session.SetInMViewMaintenance(true);
        assert!(
            session
                .execute(&statement)
                .err()
                .unwrap()
                .to_string()
                .contains("materialized view maintenance should only run in restricted SQL mode")
        );
        session.SetInMViewMaintenance(false);
        session.SetInRestrictedSQL(true);
        assert!(
            session
                .execute(&statement)
                .err()
                .unwrap()
                .to_string()
                .contains("[planner:1288]")
        );

        session.SetInMViewMaintenance(true);
        query(&session, "begin pessimistic");
        query(
            &session,
            &format!("select * from {table} where {key} = 1 for update"),
        );
        query(
            &session,
            &format!("select * from {table} where {key} in (1, 2) for update"),
        );
        assert_eq!(query(&session, &statement).len(), 2);
        query(&session, "rollback");
        session.SetInMViewMaintenance(false);
        session.SetInRestrictedSQL(false);

        query(
            &session,
            &format!(
                "prepare lock_scope from 'select /*+ USE_PLAN_CACHE() */ t_lock.a, m.a from t_lock join {table} m on t_lock.a = m.a where t_lock.a > ? for update of t_lock'"
            ),
        );
        query(&session, "begin pessimistic");
        for execution in 0..3 {
            let mut rows = query(&session, "execute lock_scope using @p");
            rows.sort();
            assert_eq!(rows, [["1", "1"], ["2", "2"]]);
            assert_eq!(session.LastPlanFromCache(), execution > 0);
            query(&probe, "begin pessimistic");
            let mut rows = query(&probe, &format!("select a from {table} for update nowait"));
            rows.sort();
            assert_eq!(rows, [["1"], ["2"]]);
            query(&probe, "rollback");
            query(&probe, "begin pessimistic");
            assert!(
                probe
                    .execute("select a from t_lock for update nowait")
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("[tikv:3572]")
            );
            query(&probe, "rollback");
        }
        query(&session, "rollback");
    }

    // The typed planner stores a real shared plan. Exercise the normal hit
    // path with a distinct statement context after the named EXECUTE checks.
    let sql = "select t_lock.a from t_lock where a > ? for update of t_lock";
    let schema = domain.info_schema();
    let params = [astersql_types::datum::NewIntDatum(0)];
    let id = session.PreparePlannedKVSelect(sql, schema.clone()).unwrap();
    let mut plan = session.PlanPreparedPlannedKVSelect(id, &params).unwrap();
    assert!(!plan.FromPlanCache);
    let lock_ids = session.WithSessionVars(|vars| vars.StmtCtx.LogicalPlanLockTableIDs());
    assert_eq!(lock_ids.len(), 1);
    session.FinishPreparedKVPhysicalPlan(&mut plan, 2);

    probe.SetInMViewMaintenance(false);
    probe.SetInRestrictedSQL(false);
    let id = probe.PreparePlannedKVSelect(sql, schema).unwrap();
    probe.WithSessionVars(|vars| vars.StmtCtx.InsertLogicalPlanLockTableID(-99));
    let hit = probe.PlanPreparedPlannedKVSelect(id, &params).unwrap();
    assert!(hit.FromPlanCache);
    probe.WithSessionVars(|vars| {
        assert_eq!(vars.StmtCtx.LogicalPlanLockTableIDs(), lock_ids);
    });
}
