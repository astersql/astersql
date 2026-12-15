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

fn setup(statements: &[&str]) -> (Fixture, ConcreteSession) {
    let f = Fixture::new();
    BootstrapCanonicalDomain(f.domain.clone()).unwrap();
    let s = ConcreteSession::new(f.domain.clone());
    query(&s, "use test");
    query(&s, "set tidb_mview_enable=on");
    for sql in statements {
        query(&s, sql);
    }
    (f, s)
}

// Use only when CREATE is a prerequisite for ALTER or SHOW. Submit the parsed definition
// through the persistent create job so the worker owns all dependency links,
// initial rows and schedule checkpoints. Never use this for CREATE assertions.
pub(super) fn setup_with_view(statements: &[&str]) -> (Fixture, ConcreteSession) {
    let (f, s) = setup(&[]);
    EnableMockDDLForTest(&f.domain).unwrap();
    for sql in statements {
        let statement = astersql_parser::New().ParseOneStmt(sql, "", "").unwrap();
        if let Some(create) = statement
            .as_any()
            .downcast_ref::<ast::CreateMaterializedViewStmt>()
        {
            build_view(&f, &s, create);
        } else {
            query(&s, sql);
        }
    }
    (f, s)
}

fn build_view(f: &Fixture, s: &ConcreteSession, create: &ast::CreateMaterializedViewStmt) {
    use astersql_ddl_jobsubmit::SessionPool;
    use astersql_meta_model::group_3::{ACTION_CREATE_MATERIALIZED_VIEW, DDLReorgMeta, Job};
    let name = create.ViewName.as_ref().unwrap();
    let select = create
        .Select
        .as_ref()
        .unwrap()
        .as_any()
        .downcast_ref::<ast::SelectStmt>()
        .unwrap();
    let from = &select.From.as_ref().unwrap().TableRefs;
    let Some(ast::ResultSetNode::TableSource(source)) = from.Left.as_deref() else {
        panic!("single table required")
    };
    assert!(from.Right.is_none());
    let base = f
        .domain
        .table_by_name("test", &source.Source.Name.L)
        .unwrap();
    let log_id = base.MaterializedViewBase.as_ref().unwrap().MLogID;
    let version = f
        .domain
        .storage()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    let sql = ast::sql_restore::restore_select_stmt(select).unwrap();
    let plan = astersql_parser::New()
        .ParseOneStmt(&sql, "", "")
        .unwrap()
        .into_any()
        .downcast::<ast::SelectStmt>()
        .unwrap();
    let executor = s.compile_mview_source(*plan, version).unwrap();
    assert_eq!(executor.Schema().len(), create.Cols.len());
    let cols = create
        .Cols
        .iter()
        .zip(executor.Schema())
        .map(|(col, output)| ast::ColumnDef {
            Name: ast::ColumnName {
                Name: col.clone(),
                ..Default::default()
            },
            Tp: output.field_type.clone(),
            Options: vec![],
        })
        .collect();
    // These ALTER fixtures all group by a single non-null column.
    let [item] = select.GroupBy.as_slice() else {
        panic!("expected one group key")
    };
    let ast::ExprKind::Column(key) = &item.Expr.Kind else {
        panic!("expected a column")
    };
    let column = base
        .Columns
        .iter()
        .find(|c| c.Name.L == key.Name.L)
        .unwrap();
    assert!(astersql_parser_mysql::r#type::HasNotNullFlag(
        column.GetFlag()
    ));
    let pos = select.Fields.Fields.iter().position(|field| matches!(field.Expr.as_ref().map(|e| &e.Kind), Some(ast::ExprKind::Column(col)) if col.Name.L == key.Name.L)).unwrap();
    let primary = ast::Constraint {
        Tp: ast::ConstraintType::PrimaryKey,
        Keys: vec![ast::IndexPartSpecification {
            Column: Some(ast::ColumnName {
                Name: create.Cols[pos].clone(),
                ..Default::default()
            }),
            Length: -1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let context = astersql_meta_metabuild::NewContext::<(), std::convert::Infallible>(Vec::new());
    let mut table = astersql_ddl::BuildTableInfoFromAST(
        &context,
        &ast::CreateTableStmt {
            Table: name.clone(),
            Cols: cols,
            Constraints: vec![primary],
            ..Default::default()
        },
    )
    .unwrap();
    let mut allocator = SessionPool::get(f.pool.as_ref()).unwrap();
    allocator.begin().unwrap();
    let version = allocator.current_version().unwrap();
    allocator.lock_global_id_key(version).unwrap();
    table.ID = allocator.generate_global_ids(1).unwrap()[0];
    allocator.commit().unwrap();
    SessionPool::put(f.pool.as_ref(), allocator);
    let mode = astersql_parser_mysql::r#const::GetSQLMode(&s.state.borrow().sql_mode).unwrap();
    let refresh = create.Refresh.as_ref();
    let (start, next) = s
        .schedule_metadata(
            refresh.and_then(|r| r.StartWith.as_ref()),
            refresh.and_then(|r| r.Next.as_ref()),
            "REFRESH",
        )
        .unwrap();
    table.State = astersql_meta_model::SchemaState::None;
    table.MaterializedView = Some(astersql_meta_model::MaterializedViewInfo {
        BaseTableIDs: vec![base.ID],
        InitBuildState: astersql_meta_model::MViewInitBuildBuilding,
        SQLContent: sql,
        DefinitionSQLMode: mode,
        DefinitionDivPrecisionIncrement: s
            .session_vars
            .GetSystemVar("div_precision_increment")
            .unwrap()
            .parse()
            .unwrap(),
        RefreshMethod: "FAST".to_owned(),
        RefreshStartWith: start,
        RefreshNext: next,
        RefreshScheduleSQLMode: mode,
        ..Default::default()
    });
    let mut job = Job {
        tp: ACTION_CREATE_MATERIALIZED_VIEW,
        schema_id: f.db,
        table_id: table.ID,
        schema_name: "test".to_owned(),
        table_name: name.Name.L.clone(),
        sql_mode: mode.0 as u64,
        reorg_meta: Some(DDLReorgMeta {
            SQLMode: mode.0 as u64,
            ..Default::default()
        }),
        raw_args: serde_json::to_vec(
            &serde_json::json!({"table_info":table,"mlog_table_ids":[log_id]}),
        )
        .unwrap(),
        ..Default::default()
    };
    super::normal_ddl_submit::submit_and_wait(
        &f.pool,
        &astersql_owner::manager::Context::new(),
        None,
        &mut job,
    )
    .unwrap();
    f.domain.refresh_materialized_view_metadata().unwrap();
    let published = f.domain.table_by_name("test", &name.Name.L).unwrap();
    assert!(
        published.MaterializedView.as_ref().unwrap().InitBuildState
            == astersql_meta_model::MViewInitBuildReady
    );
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
    let (_f, s) = setup(&[
        "create table t(id bigint not null primary key,g1 int,v1 bigint not null,key idx_g1(g1))",
        "insert into t values(1,null,10)",
        "create materialized view log on t(id,g1,v1)",
        "create materialized view mv_nullable_key_agg(g1,cnt) refresh fast as select g1,count(*) as cnt from t group by g1",
    ]);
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
    let (f, s) = setup_with_view(&[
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
    let (_f, s) = setup_with_view(&[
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
    let (f, s) = setup_with_view(&[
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
    let (f, s) = setup_with_view(&[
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
    let (_f, s) = setup(&[
        "create table t(id int not null,n int not null,s varchar(10) not null,d date not null,note text not null,untouched int)",
        "create materialized view log on t(id)",
        "insert into t values (1,7,'old','2026-01-02','memo',100)",
        "alter materialized view log on t add column (n,s,d,note)",
    ]);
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
