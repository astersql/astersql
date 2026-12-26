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

// SQL-level assertions for 781d3965333. Do not substitute pre-built TableInfo
// here: these cases depend on DDL deriving the metadata from the SELECT.
use super::mview_refresh_test::query;
use super::normal_ddl_fixture::Fixture;
use super::*;

pub(super) fn setup(statements: &[&str]) -> (Fixture, ConcreteSession) {
    let f = Fixture::new();
    BootstrapCanonicalDomain(f.domain.clone()).unwrap();
    EnableMockDDLForTest(&f.domain).unwrap();
    let s = ConcreteSession::new(f.domain.clone());
    query(&s, "use test");
    query(&s, "set tidb_mview_enable=on");
    for sql in statements {
        query(&s, sql);
    }
    (f, s)
}

fn reject(s: &ConcreteSession, sql: &str, expected: &str) {
    let err = s.execute(sql).err().expect(sql).to_string();
    assert!(
        err.contains(expected),
        "{sql}: expected {expected}, got {err}"
    );
}

#[test]
fn nullable_group_key_has_non_primary_unique_index() {
    let (f, s) = setup(&[
        "create table t(id bigint not null primary key,g1 int,v1 bigint not null,key idx_g1(g1))",
        "insert into t values(1,null,10)",
        "create materialized view log on t(id,g1,v1)",
        "create materialized view mv_nullable_key_agg(g1,cnt) refresh fast as select g1,count(*) as cnt from t group by g1",
    ]);
    let view = f
        .domain
        .table_by_name("test", "mv_nullable_key_agg")
        .unwrap();
    assert!(!view.PKIsHandle && !view.IsCommonHandle);
    assert_eq!(view.Indices.len(), 1);
    assert!(view.Indices[0].Unique && !view.Indices[0].Primary);
    assert_eq!(
        query(
            &s,
            "select non_unique,index_name='PRIMARY' from information_schema.statistics where table_schema='test' and table_name='mv_nullable_key_agg'"
        ),
        vec![vec!["0", "0"]]
    );
}

#[test]
fn modify_column_propagates_to_all_dependent_objects() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values (1,10),(2,-1)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(a,cnt) as select a,count(1) from t group by a",
        "create materialized view mv_where(a,cnt) as select a,count(1) from t where b>0 group by a",
        "create materialized view mv_out_alias(k,cnt) as select a as k,count(1) from t group by a",
        "create materialized view mv_sum(a,s,cnt) as select a,sum(b),count(1) from t group by a",
        "alter table t modify column a bigint not null",
    ]);
    let jobs = query(&s, "admin show ddl jobs where JOB_TYPE='modify column'");
    assert!(!jobs.is_empty());
    let job = f
        .reader()
        .get_history_ddl_job(jobs[0][0].parse().unwrap())
        .unwrap()
        .unwrap_or_else(|| panic!("missing persisted modify column job for {jobs:?}"));
    let objects = job
        .get_involving_schema_info()
        .into_iter()
        .map(|entry| (entry.database, entry.table))
        .collect::<std::collections::BTreeSet<_>>();
    let tables = ["t", "$mlog$t", "mv", "mv_where", "mv_out_alias", "mv_sum"];
    assert_eq!(
        objects,
        tables
            .map(|name| ("test".to_owned(), name.to_owned()))
            .into_iter()
            .collect()
    );
    for name in tables {
        let col = if name == "mv_out_alias" { "k" } else { "a" };
        assert!(
            query(&s, &format!("show create table `{name}`"))[0][1]
                .contains(&format!("`{col}` bigint"))
        );
    }
    for sql in [
        "select a,cnt from mv order by a",
        "select k,cnt from mv_out_alias order by k",
    ] {
        assert_eq!(query(&s, sql), vec![vec!["1", "1"], vec!["2", "1"]]);
    }
    assert_eq!(
        query(&s, "select a,cnt from mv_where order by a"),
        vec![vec!["1", "1"]]
    );
    assert_eq!(
        query(&s, "select a,s,cnt from mv_sum order by a"),
        vec![vec!["1", "10", "1"], vec!["2", "-1", "1"]]
    );
    let modify = "alter table t modify column b bigint not null";
    reject(
        &s,
        modify,
        "does not support modifying columns used in WHERE clause",
    );
    query(&s, "drop materialized view mv_where");
    reject(
        &s,
        modify,
        "does not support modifying columns used in non-direct SELECT expressions",
    );
}

#[test]
fn change_column_preserves_group_results() {
    let (_f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values (1,10),(2,20)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(a,cnt) as select a,count(1) from t group by a",
        "alter table t change column a a bigint not null",
    ]);
    for name in ["t", "$mlog$t", "mv"] {
        let ddl = query(&s, &format!("show create table `{name}`"));
        assert!(ddl[0][1].contains("`a` bigint"), "{ddl:?}");
    }
    assert_eq!(
        query(&s, "select a,cnt from mv order by a"),
        vec![vec!["1", "1"], vec!["2", "1"]]
    );
}

#[test]
fn definition_session_metadata() {
    for (zone, name, offset, refresh, next) in [
        ("+08:00", "", 28800, "", ""),
        (
            "Asia/Shanghai",
            "Asia/Shanghai",
            0,
            "refresh fast next date_add(now(), interval 1 hour)",
            "DATE_ADD(NOW(), INTERVAL 1 HOUR)",
        ),
    ] {
        let (f, s) = setup(&[
            &format!("set time_zone='{zone}'"),
            "create table t(a int not null,b int not null)",
            "insert into t values (1,10),(1,5),(2,7)",
            "create materialized view log on t(a,b)",
        ]);
        if name.is_empty() {
            query(
                &s,
                "create materialized view mv(a,cnt_b,cnt) as select a,count(b),count(1) from t group by a",
            );
            assert_eq!(
                query(&s, "select a,cnt_b,cnt from mv order by a"),
                vec![vec!["1", "2", "2"], vec!["2", "1", "1"]]
            );
        } else {
            query(
                &s,
                &format!(
                    "create materialized view mv(a,s,cnt) {refresh} as select a,sum(b),count(1) from t group by a"
                ),
            );
            assert_eq!(
                query(&s, "select a,s,cnt from mv order by a"),
                vec![vec!["1", "15", "2"], vec!["2", "7", "1"]]
            );
        }
        let mv = f.domain.table_by_name("test", "mv").unwrap();
        let info = mv.MaterializedView.as_ref().unwrap();
        let mode = astersql_parser_mysql::r#const::GetSQLMode(&s.state.borrow().sql_mode).unwrap();
        assert_eq!(
            info.BaseTableIDs,
            [f.domain.table_by_name("test", "t").unwrap().ID]
        );
        assert_eq!(info.RefreshMethod, "FAST");
        assert!(info.RefreshStartWith.is_empty());
        assert_eq!(info.RefreshNext, next);
        assert_eq!(
            (
                info.AlertWarningSec,
                info.AlertOverdueSec,
                info.AlertRefreshFailed
            ),
            (0, 0, false)
        );
        assert_eq!(info.DefinitionSQLMode, mode);
        assert_eq!(info.RefreshScheduleSQLMode, mode);
        assert_eq!(info.DefinitionTimeZone.name, name);
        assert_eq!(info.DefinitionTimeZone.offset, offset);
    }
}

#[test]
fn invalid_definitions() {
    let (_f, s) = setup(&["create table t(a int not null,b int not null)"]);
    reject(
        &s,
        "create materialized view mv(a,cnt) as select a,count(1) from t group by a",
        "materialized view log does not exist",
    );
    query(&s, "create materialized view log on t(a,b)");
    for (query, part) in [
        (
            "a,sum(b) from t group by a",
            "must contain count(*)/count(1)",
        ),
        (
            "a,avg(b),count(1) from t group by a",
            "unsupported aggregate function",
        ),
        (
            "a,count(1) from t where rand()>0 group by a",
            "WHERE clause must be deterministic",
        ),
    ] {
        let columns = if query.contains("avg(") {
            "a,avgv,cnt"
        } else {
            "a,cnt"
        };
        reject(
            &s,
            &format!("create materialized view mv({columns}) as select {query}"),
            part,
        );
    }
}

#[test]
fn unsupported_select_clauses() {
    let (_f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "create materialized view log on t(a,b)",
    ]);
    for (sql, part) in [
        (
            "select distinct a,count(1) from t group by a",
            "SELECT DISTINCT",
        ),
        (
            "select a,count(1) from t group by a having count(1)>0",
            "HAVING clause",
        ),
        (
            "select a,count(1) from t group by a order by a",
            "ORDER BY clause",
        ),
        (
            "select a,count(1) from t group by a limit 1",
            "LIMIT clause",
        ),
        (
            "select a,count(1) from t group by a with rollup",
            "GROUP BY WITH ROLLUP",
        ),
    ] {
        reject(
            &s,
            &format!("create materialized view mv(a,cnt) as {sql}"),
            &format!("does not support {part}"),
        );
    }
}

#[test]
fn sum_temporal_columns() {
    let (_f, s) = setup(&[
        "create table t(a int not null,d date not null default '2020-01-01',dt datetime not null default '2020-01-01 00:00:00',ts timestamp not null default '2020-01-01 00:00:00',dur time not null default '00:00:00')",
        "create materialized view log on t(a,d,dt,ts,dur)",
    ]);
    for col in ["d", "dt", "ts", "dur"] {
        reject(
            &s,
            &format!(
                "create materialized view mv_{col}(a,s,cnt) as select a,sum({col}),count(1) from t group by a"
            ),
            "does not support SUM on DATE/DATETIME/TIMESTAMP/TIME column",
        );
    }
}

#[test]
fn min_requires_visible_leading_group_keys() {
    for index in ["index idx_cab(c,a,b)", "index idx_ab(a,b)"] {
        let (_f, s) = setup(&[
            &format!("create table t(a int not null,b int not null,c int not null,{index})"),
            "create materialized view log on t(a,b,c)",
        ]);
        if index.contains("idx_ab") {
            query(&s, "alter table t alter index idx_ab invisible");
        }
        reject(
            &s,
            "create materialized view mv(a,b,minc,cnt) refresh fast next now() as select a,b,MIN(c),COUNT(1) from t group by a,b",
            "requires base table index whose leading columns cover all GROUP BY columns",
        );
    }
}

#[test]
fn alert_attributes() {
    let (f, s) = setup(&[
        "create table t(a int not null)",
        "create materialized view log on t(a)",
    ]);
    for (attrs, part) in [
        ("unknown=1", "unsupported ATTRIBUTES key"),
        (
            "mview_alert_warning=-1",
            "must be non-negative integer seconds",
        ),
        ("mview_alert_refresh_failed=maybe", "must be yes or no"),
        (
            "mview_alert_warning=600,mview_alert_overdue=300",
            "must be less than or equal",
        ),
    ] {
        reject(
            &s,
            &format!(
                "create materialized view mv(a,cnt) attributes='{attrs}' as select a,count(1) from t group by a"
            ),
            part,
        );
    }
    query(
        &s,
        "create materialized view mv(a,cnt) attributes='mview_alert_warning=0,mview_alert_overdue=0' as select a,count(1) from t group by a",
    );
    let mv = f.domain.table_by_name("test", "mv").unwrap();
    let info = mv.MaterializedView.as_ref().unwrap();
    assert_eq!(
        (
            info.AlertWarningSec,
            info.AlertOverdueSec,
            info.AlertRefreshFailed
        ),
        (0, 0, false)
    );
    reject(
        &s,
        "alter materialized view mv attributes='unknown=1'",
        "unsupported ATTRIBUTES key",
    );
}

#[test]
fn alter_comment_length() {
    let (f, s) = setup(&[
        "create table t(a int not null)",
        "create materialized view log on t(a)",
        "create materialized view mv(a,cnt) as select a,count(1) from t group by a",
    ]);
    let max = "y".repeat(2048);
    let long = format!("alter materialized view mv comment='{max}y'");
    let length = "select length(table_comment) from information_schema.tables where table_schema='test' and table_name='mv'";
    let message = "Comment for table 'mv' is too long (max = 2048)";
    query(&s, "set sql_mode='STRICT_TRANS_TABLES'");
    query(&s, &format!("alter materialized view mv comment='{max}'"));
    assert_eq!(f.domain.table_by_name("test", "mv").unwrap().Comment, max);
    assert_eq!(query(&s, length), vec![vec!["2048"]]);
    reject(&s, &long, message);
    query(&s, "set sql_mode=''");
    query(&s, "alter materialized view mv comment=''");
    query(&s, &long);
    assert_eq!(
        query(&s, "show warnings"),
        vec![vec!["Warning", "1628", message]]
    );
    assert_eq!(f.domain.table_by_name("test", "mv").unwrap().Comment, max);
    assert_eq!(query(&s, length), vec![vec!["2048"]]);
}

#[test]
fn add_logged_column_supports_new_view() {
    let (_f, s) = setup(&[
        "create table t(a int not null,b int not null,c int not null)",
        "insert into t values (1,10,100),(1,20,200),(2,30,300)",
        "create materialized view log on t(a,b)",
    ]);
    let create = "create materialized view mv(a,s,cnt) refresh fast as select a,sum(c),count(1) from t group by a";
    reject(
        &s,
        create,
        "materialized view log does not contain column c",
    );
    query(&s, "alter materialized view log on t add column (c)");
    query(&s, create);
    let rows = "select a,s,cnt from mv order by a";
    assert_eq!(
        query(&s, rows),
        vec![vec!["1", "300", "2"], vec!["2", "300", "1"]]
    );
    query(&s, "update t set c=150 where a=1 and b=10");
    query(&s, "insert into t values (2,40,400)");
    query(&s, "refresh materialized view mv fast");
    assert_eq!(
        query(&s, rows),
        vec![vec!["1", "350", "2"], vec!["2", "700", "2"]]
    );
}

#[test]
fn add_generated_log_column() {
    let (_f, s) = setup(&[
        "create table t(id int,b blob,j json,g1 int,g2 int as (g1 + 1) stored)",
        "create materialized view log on t(id)",
        "insert into t(id,g1) values(1,10)",
        "alter materialized view log on t add column (g2)",
        "update t set g1=20 where id=1",
    ]);
    let mut rows = query(
        &s,
        "select id,g2,`_MLOG$_DML_TYPE`,`_MLOG$_OLD_NEW` from `$mlog$t` where `_MLOG$_DML_TYPE`='U'",
    );
    rows.sort();
    assert_eq!(
        rows,
        vec![vec!["1", "11", "U", "-1"], vec!["1", "21", "U", "1"]]
    );
}

#[test]
fn alter_purge_schedule_uses_definition_mode_in_utc() {
    let (f, s) = setup(&[
        "create table t(a int)",
        "create materialized view log on t(a)",
    ]);
    EnableMockDDLForTest(&f.domain).unwrap();
    reject(
        &s,
        "alter materialized view log on t purge start with 1 next date_add(now(),interval 1 hour)",
        "PURGE START WITH expression must return DATE/DATETIME/TIMESTAMP",
    );
    reject(
        &s,
        "alter materialized view log on t purge next 300",
        "PURGE NEXT expression must return DATE/DATETIME/TIMESTAMP",
    );
    reject(
        &s,
        "alter materialized view log on t purge immediate",
        "PURGE IMMEDIATE is not supported for ALTER MATERIALIZED VIEW LOG",
    );
    for sql in [
        "alter materialized view log on t purge start with current_date next date_add(now(),interval 1 hour)",
        "set time_zone='+08:00'",
        "set sql_mode='PIPES_AS_CONCAT'",
        "alter materialized view log on t purge next cast(date_add('2030-01-01',interval (1 || 2) day) as datetime)",
    ] {
        query(&s, sql);
    }
    let table = f.domain.table_by_name("test", "$mlog$t").unwrap();
    assert_eq!(
        table
            .MaterializedViewLog
            .as_ref()
            .unwrap()
            .PurgeScheduleSQLMode,
        astersql_parser_mysql::r#const::GetSQLMode("PIPES_AS_CONCAT").unwrap()
    );
    assert_eq!(
        query(
            &s,
            &format!(
                "select NEXT_PURGE_UNIX_SECONDS=TIMESTAMPDIFF(SECOND,'1970-01-01 00:00:00','2030-01-13 00:00:00') from mysql.tidb_mlog_purge_info where MLOG_ID={}",
                table.ID
            )
        ),
        vec![vec!["1"]]
    );
}

#[test]
fn alter_refresh_schedule_uses_definition_mode_in_utc() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(a,s,cnt) refresh fast start with current_date next date_add(now(),interval 1 hour) as select a,sum(b),count(1) from t group by a",
        "alter materialized view mv refresh start with current_date next date_add(now(),interval 1 hour)",
        "set time_zone='+08:00'",
        "set sql_mode='PIPES_AS_CONCAT'",
        "alter materialized view mv refresh next cast(date_add('2030-01-01',interval (1 || 2) day) as datetime)",
    ]);
    let table = f.domain.table_by_name("test", "mv").unwrap();
    assert_eq!(
        table
            .MaterializedView
            .as_ref()
            .unwrap()
            .RefreshScheduleSQLMode,
        astersql_parser_mysql::r#const::GetSQLMode("PIPES_AS_CONCAT").unwrap()
    );
    assert_eq!(
        query(
            &s,
            &format!(
                "select NEXT_REFRESH_UNIX_SECONDS=TIMESTAMPDIFF(SECOND,'1970-01-01 00:00:00','2030-01-13 00:00:00') from mysql.tidb_mview_refresh_info where MVIEW_ID={}",
                table.ID
            )
        ),
        vec![vec!["1"]]
    );
}

#[test]
fn add_log_columns_preserves_old_rows_and_tracks_changes() {
    let (f, s) = setup(&[
        "create table t(id int not null,n int not null,s varchar(10) not null,d date not null,note text not null,untouched int)",
        "create materialized view log on t(id)",
        "insert into t values (1,7,'old','2026-01-02','memo',100)",
        "alter materialized view log on t add column (n,s,d,note)",
    ]);
    let log = f.domain.table_by_name("test", "$mlog$t").unwrap();
    assert_eq!(
        log.MaterializedViewLog
            .as_ref()
            .unwrap()
            .Columns
            .iter()
            .map(|c| c.L.as_str())
            .collect::<Vec<_>>(),
        ["id", "n", "s", "d", "note"]
    );
    assert_eq!(
        log.Columns
            .iter()
            .map(|c| c.Name.O.as_str())
            .collect::<Vec<_>>(),
        [
            "id",
            "n",
            "s",
            "d",
            "note",
            "_MLOG$_DML_TYPE",
            "_MLOG$_OLD_NEW"
        ]
    );
    for (col, expected) in log.Columns[1..5].iter().zip(["0", " ", "0000-00-00", " "]) {
        assert!(astersql_parser_mysql::r#type::HasNotNullFlag(col.GetFlag()));
        assert_eq!(
            super::row_codec::origin_default_runtime_value(col).as_deref(),
            Some(expected)
        );
    }
    assert_eq!(
        log.Columns[4].GetType(),
        astersql_parser_mysql::r#type::TypeBlob
    );
    assert_eq!(
        query(
            &s,
            "select n,hex(s),cast(d as char),hex(note),`_MLOG$_DML_TYPE`,`_MLOG$_OLD_NEW` from `$mlog$t`"
        ),
        vec![vec!["0", "20", "0000-00-00", "20", "I", "1"]]
    );
    assert!(
        query(&s, "show create materialized view log on t")[0][1]
            .contains("CREATE MATERIALIZED VIEW LOG ON `t` (`id`, `n`, `s`, `d`, `note`)")
    );
    let updates = "select id,n,s,cast(d as char),note,`_MLOG$_DML_TYPE`,`_MLOG$_OLD_NEW` from `$mlog$t` where `_MLOG$_DML_TYPE`='U'";
    query(&s, "update t set untouched=101 where id=1");
    assert!(query(&s, updates).is_empty());
    query(&s, "update t set s='new' where id=1");
    let mut rows = query(&s, updates);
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
fn add_log_columns_rejects_invalid_requests() {
    let (_f, s) = setup(&[
        "create table t(id int,b int,c int,bin blob,j json)",
        "create materialized view log on t(id)",
    ]);
    for (cols, msg) in [
        ("id", "1060"),
        ("b,b", "1060"),
        ("missing_col", "1054"),
        ("`_MLOG$_DML_TYPE`", "1060"),
        (
            "b), add column (c",
            "[ddl:8200]Unsupported ALTER MATERIALIZED VIEW LOG with multiple ADD COLUMN actions",
        ),
        (
            "bin",
            "ALTER MATERIALIZED VIEW LOG does not support BLOB column bin",
        ),
        (
            "j",
            "ALTER MATERIALIZED VIEW LOG does not support JSON column j",
        ),
    ] {
        reject(
            &s,
            &format!("alter materialized view log on t add column ({cols})"),
            msg,
        );
    }
}

#[test]
fn add_log_columns_cancel_is_atomic() {
    let (f, s) = setup(&[
        "create table t_mlog_add_column_atomic(id int,b int,c int)",
        "create materialized view log on t_mlog_add_column_atomic(id)",
    ]);
    let domain = f.domain.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let guard = astersql_testkit_testfailpoint::enable_value_call(
        "github.com/pingcap/tidb/pkg/ddl/afterWaitSchemaSynced",
        move |value| {
            let Ok(job) = serde_json::from_str::<serde_json::Value>(value) else {
                return;
            };
            if job["type"] != "multi schema change"
                || job["schema"] != "test"
                || job["table"] != "$mlog$t_mlog_add_column_atomic"
            {
                return;
            }
            assert_eq!(
                job["subjobs"],
                serde_json::json!([
                    ["b", astersql_meta_model::StateWriteReorganization],
                    ["c", astersql_meta_model::StateWriteReorganization]
                ])
            );
            let cancel = ConcreteSession::new(domain.clone());
            query(&cancel, "use test");
            query(&cancel, &format!("admin cancel ddl jobs {}", job["id"]));
            tx.send(()).unwrap();
        },
    );
    reject(
        &s,
        "alter materialized view log on t_mlog_add_column_atomic add column (b,c)",
        "Cancelled DDL job",
    );
    drop(guard);
    rx.try_recv()
        .expect("expected mlog multi-column add cancellation");
    let log = f
        .domain
        .table_by_name("test", "$mlog$t_mlog_add_column_atomic")
        .unwrap();
    assert_eq!(
        log.MaterializedViewLog.as_ref().unwrap().Columns,
        [ast::NewCIStr("id")]
    );
    assert!(
        !log.Columns
            .iter()
            .any(|c| matches!(c.Name.L.as_str(), "b" | "c"))
    );
    let stored = f.reader().get_table(f.db, log.ID).unwrap().unwrap();
    assert_eq!(
        stored.MaterializedViewLog.as_ref().unwrap().Columns,
        [ast::NewCIStr("id")]
    );
    assert!(
        !stored
            .Columns
            .iter()
            .any(|c| matches!(c.Name.L.as_str(), "b" | "c"))
    );
    let ddl = &query(
        &s,
        "show create materialized view log on t_mlog_add_column_atomic",
    )[0][1];
    assert!(ddl.contains("CREATE MATERIALIZED VIEW LOG ON `t_mlog_add_column_atomic` (`id`)"));
    assert!(!ddl.contains("`b`") && !ddl.contains("`c`"));
}

#[test]
fn output_mlog_modify_column() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(k,l,cnt) as select a,b,count(1) from t group by a,b",
        "create materialized view log on mv(k,l)",
        "alter table t modify column a bigint not null, modify column b bigint not null",
    ]);
    for name in ["t", "$mlog$t", "mv", "$mlog$mv"] {
        let table = f.domain.table_by_name("test", name).unwrap();
        for c in &table.Columns[..2] {
            assert_eq!(
                c.GetType(),
                astersql_parser_mysql::r#type::TypeLonglong,
                "{name} {}",
                c.Name.O
            );
        }
    }
    query(&s, "insert into t values(2147483648,2147483649)");
    query(&s, "refresh materialized view mv fast");
    assert_eq!(
        query(&s, "select k,l from `$mlog$mv`"),
        vec![vec!["2147483648", "2147483649"]]
    );
}

#[test]
fn output_mlog_ddl() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(a,s,cnt) as select a,sum(b),count(1) from t group by a",
    ]);
    let mv = f.domain.table_by_name("test", "mv").unwrap();
    let lock = format!("mv_refresh_{}_{}", f.db, mv.ID);
    let create = "create materialized view log on mv(a)";
    assert_eq!(
        query(&s, &format!("select get_lock('{lock}',0)"))[0][0],
        "1"
    );
    reject(&s, create, "refresh is running");
    query(&s, &format!("select release_lock('{lock}')"));
    query(&s, create);
    assert_eq!(
        query(&s, &format!("select get_lock('{lock}',0)"))[0][0],
        "1"
    );
    query(&s, &format!("select release_lock('{lock}')"));
    for stmt in [
        "drop materialized view mv",
        "drop materialized view if exists mv",
    ] {
        reject(
            &s,
            stmt,
            "DROP MATERIALIZED VIEW with materialized view log",
        );
    }
    for mode in ["in place", "out of place"] {
        reject(
            &s,
            &format!("refresh materialized view mv complete {mode}"),
            "with a materialized view log",
        );
    }
    for mode in ["fast", "complete delta apply"] {
        query(&s, "update t set b=b+1");
        query(&s, &format!("refresh materialized view mv {mode}"));
        assert!(query(&s, "select * from `$mlog$mv`").is_empty());
    }
    assert_eq!(query(&s, "select s from mv"), vec![vec!["12"]]);
    query(&s, "drop materialized view log on mv");
    query(&s, "drop materialized view mv");
    assert!(f.domain.table_by_name("test", "$mlog$mv").is_err());
}

#[test]
fn output_mlog_batch_rollback() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(k,l,cnt) as select a,b,count(1) from t group by a,b",
        "create materialized view log on mv(k,l)",
    ]);
    let alter = "alter table t modify column a bigint not null, modify column b bigint not null";
    let failure = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/ddl/mockUpdateVersionAndTableInfoErr",
        "1*return(1)",
    );
    reject(&s, alter, "mock update version and tableInfo error");
    drop(failure);
    for name in ["t", "$mlog$t", "mv", "$mlog$mv"] {
        let id = f.domain.table_by_name("test", name).unwrap().ID;
        let table = f.reader().get_table(f.db, id).unwrap().unwrap();
        for c in &table.Columns[..2] {
            assert_eq!(
                c.GetType(),
                astersql_parser_mysql::r#type::TypeLong,
                "{name}"
            );
        }
    }
    query(&s, alter);
}

#[test]
fn output_mlog_late_dependency() {
    use astersql_meta_model::group_3::{ACTION_MODIFY_COLUMN, InvolvingSchemaInfo, Job};
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "create materialized view log on t(a,b)",
        "create materialized view known(k,l,cnt) as select a,b,count(1) from t group by a,b",
        "create materialized view log on known(k,l)",
    ]);
    let base = f.domain.table_by_name("test", "t").unwrap();
    let mut cols = base.Columns.clone();
    for c in &mut cols {
        c.SetType(astersql_parser_mysql::r#type::TypeLonglong);
        c.SetFlen(20);
    }
    let mut job=Job{
        tp:ACTION_MODIFY_COLUMN,schema_id:f.db,table_id:base.ID,schema_name:"test".into(),table_name:"t".into(),
        involving_schema_info:["t","$mlog$t","known","$mlog$known"].into_iter().map(|name|InvolvingSchemaInfo{database:"test".into(),table:name.into(),..Default::default()}).collect(),
        raw_args:serde_json::to_vec(&serde_json::json!({"column":cols[0],"old_column_name":cols[0].Name,"mview_batch":[cols[1]]})).unwrap(),
        ..Default::default()
    };
    query(
        &s,
        "create materialized view late_mv(k,l,cnt) as select a,b,count(1) from t group by a,b",
    );
    query(&s, "create materialized view log on late_mv(k,l)");
    query(
        &s,
        "create materialized view late_b(l,cnt) as select b,count(1) from t group by b",
    );
    query(&s, "create materialized view log on late_b(l)");
    query(
        &s,
        "create materialized view late_child(x,y,cnt) as select k,l,count(1) from known group by k,l",
    );
    query(&s, "create materialized view log on late_child(x,y)");
    query(
        &s,
        "create materialized view late_leaf(i,j,cnt) as select x,y,count(1) from late_child group by x,y",
    );
    assert!(
        job.involving_schema_info
            .iter()
            .all(|info| !info.table.contains("late"))
    );
    let names = [
        "$mlog$t",
        "known",
        "$mlog$known",
        "late_mv",
        "$mlog$late_mv",
        "late_b",
        "$mlog$late_b",
        "late_child",
        "$mlog$late_child",
        "late_leaf",
    ];
    let ids = names.map(|name| f.domain.table_by_name("test", name).unwrap().ID);
    f.domain
        .ddl()
        .unwrap()
        .submit_persistent_job(&mut job)
        .unwrap();
    let mut tx = f
        .domain
        .storage_handle()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    let raw = tx
        .Get(
            &kv::Context::default(),
            astersql_meta::transaction_meta_string_key(
                format!("Diff:{}", job.last_schema_version).as_bytes(),
            ),
            &[],
        )
        .unwrap()
        .Value;
    tx.Rollback().unwrap();
    let diff: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let affected = diff["affected_options"].as_array().unwrap();
    assert_eq!(affected.len(), ids.len());
    for id in ids {
        assert!(affected.iter().any(|entry| entry["table_id"] == id));
        let table = f.reader().get_table(f.db, id).unwrap().unwrap();
        let count = if table.Name.L.ends_with("late_b") {
            1
        } else {
            2
        };
        for c in &table.Columns[..count] {
            assert_eq!(c.GetType(), astersql_parser_mysql::r#type::TypeLonglong);
        }
    }
}

#[test]
fn output_mlog_lock_until_sync() {
    use astersql_testkit_testfailpoint as fp;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;
    for rollback in [false, true] {
        let (f, s) = setup(&[
            "create table t(a int not null,b int not null)",
            "create materialized view log on t(a,b)",
            "create materialized view mv_sync(a,s,cnt) as select a,sum(b),count(1) from t group by a",
        ]);
        let (ready, wait) = mpsc::channel();
        let (release, rx) = mpsc::channel();
        let rx = Mutex::new(Some(rx));
        let hook = fp::enable_value_call(
            "github.com/pingcap/tidb/pkg/ddl/beforeWaitSchemaSynced",
            move |name| {
                if name == "$mlog$mv_sync"
                    && let Some(resume) = rx.lock().unwrap().take()
                {
                    let _ = ready.send(());
                    let _ = resume.recv_timeout(Duration::from_secs(15));
                }
            },
        );
        let fault = rollback.then(|| {
            fp::enable(
                "github.com/pingcap/tidb/pkg/ddl/mockInsertMLogPurgeTableNotExists",
                "return(true)",
            )
        });
        let domain = f.domain.clone();
        let create = std::thread::spawn(move || {
            let session = ConcreteSession::new(domain);
            query(&session, "use test");
            query(&session, "set tidb_mview_enable=on");
            session
                .execute("create materialized view log on mv_sync(a,s,cnt)")
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        let reached = wait.recv_timeout(Duration::from_secs(15));
        let conflict = s.execute("refresh materialized view mv_sync fast").err();
        let _ = release.send(());
        let result = create.join().unwrap();
        drop((hook, fault));
        reached.unwrap();
        assert!(
            conflict
                .unwrap()
                .to_string()
                .contains("another refresh or materialized view log creation is running")
        );
        if rollback {
            let e = result.unwrap_err();
            assert!(e.contains("tidb_mlog_purge_info"), "{e}");
            assert!(f.domain.table_by_name("test", "$mlog$mv_sync").is_err());
        } else {
            result.unwrap();
        }
        let id = f.domain.table_by_name("test", "mv_sync").unwrap().ID;
        let lock = format!("mv_refresh_{}_{}", f.db, id);
        assert_eq!(
            query(&s, &format!("select get_lock('{lock}',1)"))[0][0],
            "1"
        );
        assert_eq!(
            query(&s, &format!("select release_lock('{lock}')"))[0][0],
            "1"
        );
    }
}

#[test]
fn output_mlog_ready_lifecycle() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10)",
        "create materialized view log on t(a,b)",
        "create materialized view mv(a,s,cnt) as select a,sum(b),count(1) from t group by a",
        "create materialized view log on mv(a)",
    ]);
    let view = || f.domain.table_by_name("test", "mv").unwrap();
    let log = f.domain.table_by_name("test", "$mlog$mv").unwrap();
    let id = view().ID;
    assert_eq!(log.MaterializedViewLog.as_ref().unwrap().BaseTableID, id);
    assert_eq!(view().MaterializedViewBase.as_ref().unwrap().MLogID, log.ID);
    let show = || query(&s, "show create materialized view log on mv")[0][1].clone();
    assert!(show().contains("CREATE MATERIALIZED VIEW LOG ON `mv` (`a`)"));
    query(&s, "alter materialized view log on mv add column (s,cnt)");
    assert!(show().contains("CREATE MATERIALIZED VIEW LOG ON `mv` (`a`, `s`, `cnt`)"));
    query(
        &s,
        "alter materialized view log on mv purge next date_add(now(),interval 1 hour)",
    );
    let purge = || {
        query(
            &s,
            &format!(
                "select next_purge_unix_seconds from mysql.tidb_mlog_purge_info where mlog_id={}",
                log.ID
            ),
        )
    };
    assert_ne!(purge()[0][0], "<nil>");
    query(&s, "purge materialized view log on mv");
    reject(
        &s,
        "drop materialized view if exists mv",
        "with materialized view log",
    );
    assert_eq!(view().ID, id);
    assert_eq!(purge().len(), 1);
    query(&s, "drop materialized view log on mv");
    assert!(purge().is_empty());
    assert!(
        view()
            .MaterializedViewBase
            .as_ref()
            .is_none_or(|b| b.MLogID == 0)
    );
    assert_eq!(query(&s, "select * from mv"), vec![vec!["1", "10", "1"]]);
    query(&s, "drop materialized view mv");
}

#[path = "mview_nested_test.rs"]
mod nested;
