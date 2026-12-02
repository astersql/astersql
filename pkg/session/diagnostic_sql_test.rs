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

use astersql_session::runtime::CreateUnbootstrappedRootSessionForTest;
use astersql_session::testutil::TestSession;

#[path = "diagnostic_sql.rs"]
mod diagnostic_sql;

#[test]
fn TestDiagnosticSQLAllowlist() {
    let mut parser = astersql_parser::New();
    for (sql, allowed) in [
        (
            "recommend index return result for 'select * from t where a=1'",
            true,
        ),
        (
            "recommend index return result for 'select * from t where a=1' with max_num_index = 1",
            true,
        ),
        (
            "recommend index return result for 'select a from t1 union all select a from t2'",
            true,
        ),
        (
            "recommend index return result for 'select * from t where a=1; select * from t where b=1'",
            true,
        ),
        (
            "recommend index return result for 'select * from t where a = (select max(a) from t)'",
            true,
        ),
        ("recommend index return result for ''", true),
        ("recommend index return result for 'not sql'", false),
        (
            "recommend index return result for 'select * from t for update'",
            false,
        ),
        (
            "recommend index return result for 'select get_lock(''x'', 0)'",
            false,
        ),
        (
            "recommend index return result for 'select 1 into outfile ''/tmp/diagnostic.out'''",
            false,
        ),
        (
            "recommend index return result for 'insert into t values (1)'",
            false,
        ),
        (
            "recommend index return result for 'select * from t where a=1; delete from t'",
            false,
        ),
        (
            "recommend index return result for 'select * from t for update; not sql'",
            false,
        ),
        ("recommend index run for 'select * from t where a=1'", false),
        ("recommend index run", false),
        ("recommend index set max_num_index = 1", false),
        ("recommend index show option", false),
        ("recommend index apply 1", false),
        (
            "recommend index return result for ' ; /* empty batch */ ; '",
            false,
        ),
        (
            "recommend index return result for 'select * from t where a=1; not sql'",
            false,
        ),
        (
            "recommend index return result for 'select (select @x := 1)'",
            false,
        ),
        (
            "recommend index return result for 'select 1 union all values row(2)'",
            false,
        ),
    ] {
        let (statements, _) = parser
            .ParseSQL(sql, &[])
            .unwrap_or_else(|error| panic!("parse {sql}: {error}"));
        assert_eq!(statements.len(), 1, "{sql}");
        assert_eq!(
            diagnostic_sql::is_diagnostic_sql_allowed(statements[0].as_ref(), "test", |_, _| false),
            allowed,
            "{sql}",
        );
    }
}

fn assert_allowed(session: &astersql_session::runtime::ConcreteSession, sql: &str) {
    session
        .execute(sql)
        .unwrap_or_else(|error| panic!("diagnostic SQL should be allowed: {sql}: {error}"));
}

fn assert_rejected(session: &astersql_session::runtime::ConcreteSession, sql: &str) {
    let error = match session.execute(sql) {
        Err(error) => error,
        Ok(_) => panic!("diagnostic SQL should be rejected: {sql}"),
    };
    assert!(
        error.to_string().contains("Running in read-only mode"),
        "unexpected diagnostic guard error for {sql}: {error}"
    );
}

fn assert_admitted(session: &astersql_session::runtime::ConcreteSession, sql: &str) {
    if let Err(error) = session.execute(sql) {
        assert!(
            !error.to_string().contains("Running in read-only mode"),
            "diagnostic allowlist rejected {sql}: {error}"
        );
    }
}

#[test]
fn TestDiagnosticSQLExecutionGuard() {
    let (_domain, session) =
        CreateUnbootstrappedRootSessionForTest().expect("create diagnostic test session");

    for sql in [
        "create database if not exists test",
        "create database if not exists mysql",
        "create table test.t (a int)",
        "create table test.t1 (a int)",
        "create table test.t2 (a int)",
        "create table test.diagnostic_user_table (a int)",
        astersql_meta_metadef::CreateIndexAdvisorResultsTable,
        astersql_meta_metadef::CreateTiDBKernelOptionsTable,
        "insert into mysql.tidb_kernel_options(module, name, value) values ('index_advisor', 'max_num_query', '5')",
        "create table mysql.user (user varchar(32))",
        "create view mysql.diagnostic_user_view as select * from test.t",
    ] {
        session
            .execute(sql)
            .unwrap_or_else(|error| panic!("prepare diagnostic fixture {sql}: {error}"));
    }
    session
        .execute("select 1")
        .expect("normal mode must remain unrestricted");

    astersql_config::diagnosticmode::Initialize(true).expect("enable diagnostic mode");

    for sql in [
        "explain select 1",
        "explain select * from t1 join t2 on t1.a = t2.a",
        "use test",
        "show databases",
        "show tables",
        "show create table mysql.user",
        "select count(*) from information_schema.tables",
        "select * from mysql.user where exists (select * from information_schema.tables)",
        "select count(*) from mysql.user",
        "with cte as (select * from mysql.user) select count(*) from cte",
        "with recursive cte as (select user from mysql.user union all select user from cte) select * from cte limit 1",
        "select (select count(*) from mysql.user) from information_schema.tables limit 1",
        "select user from mysql.user union all select user from mysql.user",
        "use mysql",
        "select count(*) from user",
        "use test",
    ] {
        assert_allowed(&session, sql);
    }
    // These branches are admitted by the Go allowlist even though the compact
    // Rust executor does not yet execute every EXPLAIN shape.
    for sql in [
        "explain select a from t1 union all select a from t2",
        "explain with cte as (select 1 as a) select a from cte",
    ] {
        assert_admitted(&session, sql);
    }

    for sql in [
        "select 1",
        "recommend index run for 'select * from diagnostic_user_table where a = 1'",
        "recommend index set max_num_index = 1",
        "recommend index show option",
        "recommend index return result for 'select * from diagnostic_user_table for update'",
        "recommend index return result for 'insert into diagnostic_user_table values (1)'",
        "select * from test.t",
        "select * from mysql.diagnostic_user_view",
        "select * from mysql.user join test.t",
        "select (select a from test.t) from mysql.user",
        "select (select @x := 1) from mysql.user",
        "with cte as (select 1) select * from cte",
        "with cte as (select * from test.t) select * from cte",
        "with t as (select * from t) select * from t",
        "(with cte as (select user from mysql.user) select user from cte) union all select user from cte",
        "with cte as (select * from mysql.user) select * from (with cte as (select * from test.t) select * from cte) nested",
        "select * from mysql.user union all select * from test.t",
        "select * from mysql.user for update",
        "select @x := 1 from mysql.user",
        "select * from mysql.user into outfile '/tmp/diagnostic.out'",
        "select * from mysql.user where exists (select * from test.t)",
        "select get_lock('diagnostic', 0) from mysql.user",
        "select /*+ set_var(max_execution_time=1) */ * from mysql.user",
        "insert into test.t values (1)",
        "begin",
        "create table test.blocked (a int)",
        "explain analyze select 1",
        "explain select 1 for update",
        "explain select (select 1)",
        "explain select nextval(test.seq)",
        "explain select setval(test.seq, 1)",
        "explain select last_insert_id(1)",
        "explain select @x := 1",
        "explain select 1 into outfile '/tmp/diagnostic.out'",
        "explain select 1 union all values row(2)",
        "explain insert into test.t values (1)",
        "show tables where @x := 1",
        "show profile",
        "show table test.t regions",
    ] {
        assert_rejected(&session, sql);
    }

    let prepare_error = TestSession::PrepareStmt(&session, "select 1")
        .expect_err("binary protocol prepare must be rejected in diagnostic mode");
    assert!(
        prepare_error
            .to_string()
            .contains("Running in read-only mode")
    );

    session.SetInRestrictedSQL(true);
    assert_allowed(&session, "select 1");
    let mut result_sets = session
        .execute("select count(*) from test.t")
        .expect("restricted internal SQL must remain available");
    let row = result_sets
        .first_mut()
        .expect("COUNT returns one result set")
        .next_row()
        .expect("read COUNT row")
        .expect("COUNT returns one row");
    assert_eq!(row, vec!["0"], "rejected INSERT must not mutate the table");
    session.SetInRestrictedSQL(false);

    for sql in [
        "recommend index return result for 'select * from diagnostic_user_table where a = 1'",
        "recommend index return result for 'select * from diagnostic_user_table where a = 1' with max_num_index = 1",
    ] {
        let mut result_sets = session
            .execute(sql)
            .unwrap_or_else(|error| panic!("execute {sql}: {error}"));
        assert_eq!(result_sets.len(), 1, "{sql}");
        let result_set = &mut result_sets[0];
        let row = result_set
            .next_row()
            .unwrap_or_else(|error| panic!("read recommendation for {sql}: {error}"))
            .unwrap_or_else(|| panic!("expected a recommendation for {sql}"));
        assert_eq!(row[0], "test", "{sql}");
        assert_eq!(row[1], "diagnostic_user_table", "{sql}");
        assert_eq!(row[3], "a", "{sql}");
        assert_eq!(row.len(), 8, "{sql}");
        assert!(row[7].starts_with("CREATE INDEX "), "{sql}");
        while result_set
            .next_row()
            .unwrap_or_else(|error| panic!("read remaining recommendations for {sql}: {error}"))
            .is_some()
        {}
        result_set.close().expect("close recommendation result set");
    }

    let mut invalid = session
        .execute("recommend index return result for 'select * from diagnostic_user_table where a = 1' with max_num_index = 0")
        .expect("option validation is done while fetching recommendations");
    let error = invalid[0]
        .next_row()
        .expect_err("reject a zero index limit");
    assert!(error.to_string().contains("max_num_index"), "{error}");
    invalid[0].close().expect("close invalid option result set");

    let mut result_sets = session
        .execute("recommend index return result for 'select * from diagnostic_user_table where a = (select max(a) from diagnostic_user_table)'")
        .expect("diagnostic mode must admit the recommendation with a subquery");
    assert_eq!(result_sets.len(), 1);
    let error = result_sets[0]
        .next_row()
        .expect_err("the advisor must refuse planning-time evaluation of the subquery")
        .to_string();
    assert!(!error.contains("Running in read-only mode"), "{error}");
    assert!(error.contains("43817"), "{error}");
    result_sets[0].close().expect("close subquery result set");

    assert_recommend_from_persisted_summary(&session);

    let mut stored = session
        .execute("select count(*) from mysql.index_advisor_results")
        .expect("read persisted recommendations");
    assert_eq!(
        stored[0].next_row().expect("read result count"),
        Some(vec!["0".to_owned()]),
        "RETURN RESULT must not persist any recommendations",
    );
    stored[0].close().expect("close persisted results query");
}

fn assert_recommend_from_persisted_summary(session: &astersql_session::runtime::ConcreteSession) {
    use astersql_util_stmtsummary_v2 as summary;

    struct SummaryDirectory(std::path::PathBuf);
    impl Drop for SummaryDirectory {
        fn drop(&mut self) {
            summary::Close();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let directory =
        std::env::temp_dir().join(format!("diagnostic-advisor-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).expect("create statement summary directory");
    let directory = SummaryDirectory(directory);
    summary::Setup(&summary::Config {
        Filename: directory.0.join("statements.log").display().to_string(),
        ..Default::default()
    })
    .expect("enable persistent statement summaries");
    let mut info = summary::StmtExecInfo {
        SchemaName: "test".to_owned(),
        Digest: "diagnostic-advisor-summary".to_owned(),
        Succeed: true,
        ..Default::default()
    };
    info.StmtCtx.StmtType = "Select".to_owned();
    info.StmtCtx.OriginalSQL = "select * from diagnostic_user_table where a = 1".to_owned();
    summary::Add(&info);

    let mut sets = session
        .execute("recommend index return result for ''")
        .expect("admit recommendation from statement summaries");
    assert_eq!(sets.len(), 1);
    let row = sets[0]
        .next_row()
        .expect("read recommendation from summary")
        .expect("current summary adds a candidate");
    assert_eq!(row[0], "test");
    assert_eq!(row[1], "diagnostic_user_table");
    assert_eq!(row[3], "a");
    sets[0]
        .close()
        .expect("close summary recommendation result set");
}
