// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

// `table_test.go` 的 Rust 对照测试。
//
// 各测试通过 [`crate::harness`] 复现同包 Go 测试的输入与预期，覆盖摘要按 digest
// 聚合、权限过滤、错误计数、敏感信息脱敏、容量淘汰、计划缓存统计与索引顾问消费。
// 这里由 harness 建模 SQL 执行及会话状态，不依赖完整的 mockstore/session 栈。

use crate::harness::{self, Env, RecordOpts};
use astersql_util_stmtsummary_v2::{
    AvgQueuedRcTimeStr, AvgRequestUnitRead, AvgRequestUnitWrite, DigestStr, ExecCountStr,
    GenerateStmtExecInfo4Test, MaxQueuedRcTimeStr, MaxRequestUnitRead, MaxRequestUnitWrite,
    NewMemReader, NewStmtSummary4Test, SelectRUDetailsForStatementSummary, UTC, model,
};
use std::sync::MutexGuard;

#[test]
fn go_merge_38_ru_versions_reach_statement_summary_table() {
    let names = [
        DigestStr,
        ExecCountStr,
        AvgRequestUnitRead,
        MaxRequestUnitRead,
        AvgRequestUnitWrite,
        MaxRequestUnitWrite,
        AvgQueuedRcTimeStr,
        MaxQueuedRcTimeStr,
    ];
    let columns = names.map(|name| {
        let mut column = model::ColumnInfo::default();
        column.Name.O = name.into();
        column
    });
    for version in [1_u8, 2] {
        for is_write in [false, true] {
            let summary = NewStmtSummary4Test(10);
            let digest = format!("ru_v{version}_{is_write}");
            let mut info = GenerateStmtExecInfo4Test(&digest);
            let raw = info.RUDetail.take();
            info.RUDetail = SelectRUDetailsForStatementSummary(raw, version, Some(27.0), is_write);
            summary.Add(&info);
            let reader = NewMemReader(
                Some(summary.as_ref()),
                &columns,
                "",
                UTC,
                None,
                false,
                None,
                vec![],
            );
            let rows = reader.Rows();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0][0].GetString(), digest);
            assert_eq!(rows[0][1].GetInt64(), 1);
            let (read, write) = if version == 2 {
                if is_write { (0.0, 27.0) } else { (27.0, 0.0) }
            } else {
                (1.2, 3.4)
            };
            for (index, expected) in [(2, read), (3, read), (4, write), (5, write)] {
                assert_eq!(rows[0][index].GetFloat64(), expected);
            }
            assert_eq!(rows[0][6].GetInt64(), 2_000_000);
            assert_eq!(rows[0][7].GetInt64(), 2_000_000);
            summary.Close();
        }
    }
}

/// 持有独占测试锁和隔离的语句摘要环境，避免全局配置在并行测试间相互污染。
struct Fixture {
    _guard: MutexGuard<'static, ()>,
    env: Env,
}

/// 获取串行化锁并创建恢复为默认配置的测试环境。
fn setup() -> Fixture {
    Fixture {
        _guard: harness::test_guard(),
        env: Env::setup(),
    }
}

#[test]
// 固定规范化 SQL 的 digest，防止摘要分组键偏离 TiDB 的标准算法。
fn test_stmt_summary_uses_canonical_tidb_digest() {
    let normalized = harness::normalize_digest_text("show databases;");
    assert_eq!(normalized, "show databases");
    assert_eq!(
        harness::digest_hex(&normalized),
        "0e247706bf6e791fbf4af8c8e7658af5ffc45c63179871202d8f91551ee03161"
    );
}

#[test]
// 验证索引顾问会累积消费语句摘要，并为不同过滤列分别生成建议。
fn test_stmt_summary_index_advisor() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("use test");
    env.must_exec("create table t (a int, b int, c int)");
    env.must_query_err("recommend index run");

    env.must_query("select a from t where a=1");
    let rows = env.must_query("recommend index run");
    assert_eq!(rows[0][2], "idx_a");

    env.must_query("select b from t where b=1");
    let rows = env.must_query("recommend index run");
    assert_eq!(rows[0][2], "idx_a");
    assert_eq!(rows[1][2], "idx_b");

    let rows = env.must_query(
        "select index_columns, index_details->'$.Reason' from mysql.index_advisor_results",
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], "a");
    assert_eq!(
        rows[0][1],
        "\"Column [a] appear in Equal or Range Predicate clause(s) in query: select `a` from `test` . `t` where `a` = ?\""
    );
    assert_eq!(rows[1][0], "b");
    assert_eq!(
        rows[1][1],
        "\"Column [b] appear in Equal or Range Predicate clause(s) in query: select `b` from `test` . `t` where `b` = ?\""
    );
    env.close();
}

#[test]
fn test_stmt_summary_index_advisor_null_schema() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("use test");
    env.must_exec("create table t (a int, b int, c int)");
    env.must_query_err("recommend index run");

    // 新会话未执行 USE 时，仍应从带库名的 SQL 中恢复目标表。
    env.auth("root", "%");
    env.must_query("select a from test.t where a=1");
    let rows = env.must_query("recommend index run");
    assert_eq!(rows[0][2], "idx_a");
    env.must_query("select b from test.t where b=1");
    let rows = env.must_query("recommend index run");
    assert_eq!(rows[0][2], "idx_a");
    assert_eq!(rows[1][2], "idx_b");
    env.close();
}

#[test]
// 验证摘要表的列元数据、同 digest 聚合，以及全局开关关闭后的清空语义。
fn test_stmt_summary_table() {
    let mut fx = setup();
    let env = &mut fx.env;
    let comment = env.must_query(
        "select column_comment from information_schema.columns where table_name='STATEMENTS_SUMMARY' and column_name='STMT_TYPE'",
    );
    assert_eq!(comment, vec![vec!["Statement type".to_owned()]]);

    env.must_exec("drop table if exists t");
    env.must_exec("create table t(a int, b varchar(10), key k(a))");
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");

    env.must_exec("insert into t values(1, 'a')");
    env.must_exec("insert into t values(2, 'b')");
    env.must_exec("insert into t VALUES(3, 'c')");
    env.must_exec("/**/insert into t values(4, 'd')");

    let rows = env.must_query(
        "select stmt_type, schema_name, table_names, index_names, exec_count, sum_cop_task_num, avg_total_keys, max_total_keys, avg_processed_keys, max_processed_keys, avg_write_keys, max_write_keys, avg_prewrite_regions, max_prewrite_regions, avg_affected_rows, query_sample_text from information_schema.statements_summary where digest_text like 'insert into `t`%'",
    );
    assert!(!rows.is_empty());
    assert_eq!(rows[0][0], "Insert");
    assert_eq!(rows[0][1], "test");
    assert_eq!(rows[0][2], "test.t");
    assert_eq!(rows[0][4], "4");
    assert_eq!(rows[0][14], "1");
    assert_eq!(rows[0][15], "insert into t values(1, 'a')");

    env.must_exec("set global tidb_enable_stmt_summary = false");
    let empty = env.must_query(
        "select stmt_type, schema_name, table_names, index_names, exec_count from information_schema.statements_summary",
    );
    assert!(empty.is_empty() || empty.iter().all(|row| row.is_empty()));
    env.must_exec("set global tidb_enable_stmt_summary = on");
    env.close();
}

#[test]
// 普通用户只能看到自己的摘要；PROCESS 权限授予后才能查看其他用户记录。
fn test_stmt_summary_table_privilege() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("create table t(a int, b varchar(10), key k(a))");
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.create_user("test_user", "localhost");
    env.record_executed(
        "select * from t where a=1",
        "select * from `t` where `a` = ?",
        RecordOpts {
            user_override: Some("root@%"),
            ..RecordOpts::default()
        },
    );
    let root_rows = env.must_query(
        "select * from information_schema.statements_summary where digest_text like 'select * from `t`%'",
    );
    assert_eq!(root_rows.len(), 1);
    let root_history = env.must_query(
        "select * from information_schema.statements_summary_history where digest_text like 'select * from `t`%'",
    );
    assert_eq!(root_history.len(), 1);

    env.auth("test_user", "localhost");
    let hidden = env.must_query(
        "select * from information_schema.statements_summary where digest_text like 'select * from `t`%'",
    );
    assert_eq!(hidden.len(), 0);
    let hidden_history = env.must_query(
        "select * from information_schema.statements_summary_history where digest_text like 'select * from `t`%'",
    );
    assert_eq!(hidden_history.len(), 0);
    env.record_executed(
        "select * from t where b=1",
        "select * from `t` where `b` = ?",
        RecordOpts {
            user_override: Some("test_user@localhost"),
            ..RecordOpts::default()
        },
    );
    let own = env.must_query(
        "select * from information_schema.statements_summary where digest_text like 'select * from `t`%'",
    );
    assert_eq!(own.len(), 1);
    let own_history = env.must_query(
        "select * from information_schema.statements_summary_history where digest_text like 'select * from `t`%'",
    );
    assert_eq!(own_history.len(), 1);

    env.auth("root", "%");
    env.grant_process("test_user", "localhost");
    env.auth("test_user", "localhost");
    let all = env.must_query(
        "select * from information_schema.statements_summary where digest_text like 'select * from `t`%'",
    );
    assert_eq!(all.len(), 2);
    let all_history = env.must_query(
        "select * from information_schema.statements_summary_history where digest_text like 'select * from `t`%'",
    );
    assert_eq!(all_history.len(), 2);
    env.close();
}

#[test]
// 同一 digest 的成功、失败与警告执行应分别累计到对应计数器。
fn test_stmt_summary_error_count() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("use test");
    env.must_exec("create table stmt_summary_test(id int primary key)");
    env.record_executed(
        "insert into stmt_summary_test values(1)",
        "insert into `stmt_summary_test` values ( ? )",
        RecordOpts {
            stmt_type: "Insert",
            error: false,
            ..RecordOpts::default()
        },
    );
    env.record_executed(
        "insert into stmt_summary_test values(1)",
        "insert into `stmt_summary_test` values ( ? )",
        RecordOpts {
            stmt_type: "Insert",
            error: true,
            ..RecordOpts::default()
        },
    );
    let rows = env.must_query(
        "select exec_count, sum_errors, sum_warnings from information_schema.statements_summary where digest_text like 'insert into `stmt_summary_test`%'",
    );
    assert_eq!(
        rows[0],
        vec!["2".to_owned(), "1".to_owned(), "0".to_owned()]
    );

    env.record_executed(
        "insert ignore into stmt_summary_test values(1)",
        "insert ignore into `stmt_summary_test` values ( ? )",
        RecordOpts {
            stmt_type: "Insert",
            warning: true,
            ..RecordOpts::default()
        },
    );
    let rows = env.must_query(
        "select exec_count, sum_errors, sum_warnings from information_schema.statements_summary where digest_text like 'insert ignore into `stmt_summary_test`%'",
    );
    assert_eq!(
        rows[0],
        vec!["1".to_owned(), "0".to_owned(), "1".to_owned()]
    );
    env.close();
}

#[test]
// PREPARE 本身不进入摘要；真正执行的参数化语句才产生统计记录。
fn test_stmt_summary_prepared_statements() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("prepare stmt from 'select ?'");
    env.record_executed(
        "select ?",
        "select ?",
        RecordOpts {
            prepared: true,
            ..RecordOpts::default()
        },
    );
    let prepare_rows = env.must_query(
        "select exec_count from information_schema.statements_summary where digest_text like \"prepare%\"",
    );
    assert!(prepare_rows.is_empty());
    let select_rows = env.must_query(
        "select exec_count from information_schema.statements_summary where digest_text like \"select ?\"",
    );
    assert_eq!(select_rows, vec![vec!["1".to_owned()]]);
    env.close();
}

#[test]
// 二进制字面量应完整保留在查询样例中，不能被文本归一化意外截断。
fn test_stmt_summary_binary_values() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("create table t1 (c1 binary(16) not null primary key)");
    env.record_executed(
        "select count(*) from t1 where c1 = 0xd2e4a6b8c1f3e5d7a9b2c4d6e8f1a3b5",
        "select count ( * ) from `t1` where `c1` = ?",
        RecordOpts {
            redacted_sample:
                "select count(*) from t1 where c1 = 0xd2e4a6b8c1f3e5d7a9b2c4d6e8f1a3b5".to_owned(),
            ..RecordOpts::default()
        },
    );
    let rows = env.must_query(
        "select query_sample_text from information_schema.statements_summary where digest_text like 'select count%from `t1` where%'",
    );
    assert_eq!(
        rows[0][0],
        "select count(*) from t1 where c1 = 0xd2e4a6b8c1f3e5d7a9b2c4d6e8f1a3b5"
    );
    env.close();
}

#[test]
// 涉及口令的账户语句只能暴露脱敏后的查询样例。
fn test_stmt_summary_sensitive_query() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("create user user_sensitive identified by '123456789';");
    env.must_exec("alter user 'user_sensitive'@'%' identified by 'abcdefg';");
    env.must_exec("set password for 'user_sensitive'@'%' = 'xyzuvw';");
    let rows = env.must_query(
        "select query_sample_text from `information_schema`.`STATEMENTS_SUMMARY` where query_sample_text like '%user_sensitive%' and (query_sample_text like 'set password%' or query_sample_text like 'create user%' or query_sample_text like 'alter user%') order by query_sample_text;",
    );
    assert_eq!(
        rows,
        vec![
            vec!["alter user {user_sensitive@% password = ***}".to_owned()],
            vec!["create user {user_sensitive@% password = ***}".to_owned()],
            vec!["set password for user user_sensitive@%".to_owned()],
        ]
    );
    env.close();
}

#[test]
// 容量仅允许一个 digest 时，普通摘要表仍应同时呈现淘汰汇总行。
fn test_stmt_summary_table_other() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_enable_stmt_summary=0");
    env.must_exec("set global tidb_enable_stmt_summary=1");
    env.must_exec("set global tidb_stmt_summary_max_stmt_count=1");
    env.must_exec("show databases;");
    let rows = env
        .must_query("SELECT DIGEST_TEXT, DIGEST FROM `INFORMATION_SCHEMA`.`STATEMENTS_SUMMARY`;");
    assert!(
        rows.iter().any(|row| row[0] == "show databases"
            && row[1] == "0e247706bf6e791fbf4af8c8e7658af5ffc45c63179871202d8f91551ee03161"),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row[1] == "<nil>"), "{rows:?}");
    env.close();
}

#[test]
// 历史摘要表需保留规范 digest，并以 `<nil>` 行汇总被淘汰的语句。
fn test_stmt_summary_history_table_other() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_stmt_summary_max_stmt_count = 1");
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("set global tidb_stmt_summary_max_stmt_count=1");
    env.must_exec("show databases;");
    let rows = env.must_query(
        "SELECT DIGEST_TEXT, DIGEST FROM `INFORMATION_SCHEMA`.`STATEMENTS_SUMMARY_HISTORY`;",
    );
    assert!(
        rows.iter().any(|row| row[0] == "show databases"
            && row[1] == "0e247706bf6e791fbf4af8c8e7658af5ffc45c63179871202d8f91551ee03161"),
        "{rows:?}"
    );
    assert!(rows.iter().any(|row| row[1] == "<nil>"), "{rows:?}");
    env.close();
}

#[test]
// 非预处理计划缓存命中后，摘要中的缓存标志与命中次数必须同步更新。
fn test_performance_schema_for_non_prep_plan_cache() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("use test");
    env.must_exec("create table t (a int, key(a))");
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("set tidb_enable_non_prepared_plan_cache=1");

    env.must_query("select * from t where a=1");
    env.must_query("select * from t where a=1");
    assert_eq!(
        env.must_query("select @@last_plan_from_cache"),
        vec![vec!["1".to_owned()]]
    );
    let rows = env.must_query(
        "select exec_count, digest_text, prepared, plan_in_cache, plan_cache_hits, query_sample_text from information_schema.statements_summary where digest_text='select * from `t` where `a` = ?'",
    );
    assert_eq!(rows[0][0], "2");
    assert_eq!(rows[0][1], "select * from `t` where `a` = ?");
    assert_eq!(rows[0][3], "1");
    assert_eq!(rows[0][4], "1");
    assert_eq!(rows[0][5], "select * from t where a=1");

    env.must_query("select * from t where a=2");
    env.must_query("select * from t where a=3");
    let rows = env.must_query(
        "select exec_count, digest_text, prepared, plan_in_cache, plan_cache_hits, query_sample_text from information_schema.statements_summary where digest_text='select * from `t` where `a` = ?'",
    );
    assert_eq!(rows[0][0], "4");
    assert_eq!(rows[0][3], "1");
    assert_eq!(rows[0][4], "3");

    env.must_exec("set tidb_enable_non_prepared_plan_cache=0");
    env.must_query("select * from t where a=2");
    env.must_query("select * from t where a=3");
    let rows = env.must_query(
        "select exec_count, digest_text, prepared, plan_in_cache, plan_cache_hits, query_sample_text from information_schema.statements_summary where digest_text='select * from `t` where `a` = ?'",
    );
    assert_eq!(rows[0][0], "6");
    assert_eq!(rows[0][3], "0");
    assert_eq!(rows[0][4], "3");
    env.close();
}

#[test]
// 不可缓存原因按 digest 聚合；大量重复执行后计数仍须准确累加。
fn test_plan_cache_unqualified() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("use test");
    env.must_exec("create table t1 (a int, b int)");
    env.must_exec("create table t2 (a int, b int)");
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");

    for _ in 0..4 {
        env.record_executed(
            "select * from t1 where a<='123'",
            "select * from `t1` where `a` <= ?",
            RecordOpts {
                unqualified_reason: Some("'123' may be converted to INT"),
                ..RecordOpts::default()
            },
        );
    }
    for _ in 0..3 {
        env.record_executed(
            "select * from t1 where t1.a > (select 1 from t2 where t2.b<1)",
            "select * from `t1` where `t1` . `a` > ( select ? from `t2` where `t2` . `b` < ? )",
            RecordOpts {
                unqualified_reason: Some("query has uncorrelated sub-queries is un-cacheable"),
                ..RecordOpts::default()
            },
        );
    }
    for _ in 0..2 {
        env.record_executed(
            "select /*+ ignore_plan_cache() */ * from t1",
            "select * from `t1`",
            RecordOpts {
                unqualified_reason: Some("ignore_plan_cache hint used in SQL query"),
                ..RecordOpts::default()
            },
        );
    }
    for _ in 0..2 {
        env.record_executed(
            "select database() from t1",
            "select database ( ) from `t1`",
            RecordOpts {
                unqualified_reason: Some("query has 'database' is un-cacheable"),
                ..RecordOpts::default()
            },
        );
    }
    let rows = env.must_query(
        "select digest_text, exec_count, plan_cache_unqualified, plan_cache_unqualified_last_reason from information_schema.statements_summary where plan_cache_unqualified > 0",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                "select * from `t1`",
                "2",
                "2",
                "ignore_plan_cache hint used in SQL query"
            ],
            vec![
                "select * from `t1` where `a` <= ?",
                "4",
                "4",
                "'123' may be converted to INT"
            ],
            vec![
                "select * from `t1` where `t1` . `a` > ( select ? from `t2` where `t2` . `b` < ? )",
                "3",
                "3",
                "query has uncorrelated sub-queries is un-cacheable"
            ],
            vec![
                "select database ( ) from `t1`",
                "2",
                "2",
                "query has 'database' is un-cacheable"
            ],
        ]
        .into_iter()
        .map(|row| row.into_iter().map(str::to_owned).collect())
        .collect::<Vec<Vec<String>>>()
    );

    for _ in 0..100 {
        env.record_executed(
            "select /*+ ignore_plan_cache() */ * from t1",
            "select * from `t1`",
            RecordOpts {
                unqualified_reason: Some("ignore_plan_cache hint used in SQL query"),
                ..RecordOpts::default()
            },
        );
        env.record_executed(
            "select database() from t1",
            "select database ( ) from `t1`",
            RecordOpts {
                unqualified_reason: Some("query has 'database' is un-cacheable"),
                ..RecordOpts::default()
            },
        );
    }
    let rows = env.must_query(
        "select digest_text, exec_count, plan_cache_unqualified, plan_cache_unqualified_last_reason from information_schema.statements_summary where plan_cache_unqualified > 0",
    );
    assert!(
        rows.iter()
            .any(|row| row[0] == "select * from `t1`" && row[1] == "102")
    );
    assert!(
        rows.iter()
            .any(|row| row[0] == "select database ( ) from `t1`" && row[1] == "102")
    );
    for _ in 0..20 {
        env.record_executed(
            "select * from t1 where a<='123'",
            "select * from `t1` where `a` <= ?",
            RecordOpts {
                unqualified_reason: Some("'123' may be converted to INT"),
                ..RecordOpts::default()
            },
        );
        env.record_executed(
            "select * from t1 where a<=123",
            "select * from `t1` where `a` <= ?",
            RecordOpts::default(),
        );
    }
    let rows = env.must_query(
        "select digest_text, exec_count, plan_cache_unqualified, plan_cache_unqualified_last_reason from information_schema.statements_summary where digest_text like '%<= ?%'",
    );
    assert_eq!(
        rows[0],
        vec![
            "select * from `t1` where `a` <= ?".to_owned(),
            "44".to_owned(),
            "24".to_owned(),
            "'123' may be converted to INT".to_owned(),
        ]
    );
    env.close();
}

#[test]
// 枚举临时表、生成列、子查询等不可缓存场景，核对最后一次拒绝原因。
fn test_plan_cache_unqualified2() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("use test");
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");

    let cases = [
        (
            "select * from `t1` , `t_temp_unqualified_test` where `t1` . `a` > ?",
            "query accesses temporary tables is un-cacheable",
        ),
        (
            "select * from `t1` , `t_gen_unqualified_test` where `t1` . `a` > ?",
            "query accesses generated columns is un-cacheable",
        ),
        (
            "select * from `t1` where `t1` . `a` > ( select max ( `a` ) from `t_subquery_unqualified_test` )",
            "query has uncorrelated sub-queries is un-cacheable",
        ),
        (
            "select * from `t1` where `t1` . `a` > ( select `a` from `t_apply_unqualified_test` where `t1` . `b` > `t_apply_unqualified_test` . `b` )",
            "PhysicalApply plan is un-cacheable",
        ),
        (
            "select * from `t_ignore_unqualified_test`",
            "ignore_plan_cache hint used in SQL query",
        ),
        (
            "select user ( ) from `t_non_deterministic_1_unqualified_test`",
            "query has 'user' is un-cacheable",
        ),
        (
            "select `version` ( ) from `t_non_deterministic_2_unqualified_test`",
            "query has 'version' is un-cacheable",
        ),
        (
            "select * from `t_limit_unqualified_test` limit ?",
            "limit count is too large",
        ),
        (
            "select ? from `t_system_unqualified_test` , `information_schema` . `tables`",
            "PhysicalMemTable plan is un-cacheable",
        ),
    ];
    for (digest, reason) in cases {
        env.record_executed(
            digest,
            digest,
            RecordOpts {
                unqualified_reason: Some(reason),
                ..RecordOpts::default()
            },
        );
        let rows = env.must_query(
            "select digest_text, exec_count, plan_cache_unqualified, plan_cache_unqualified_last_reason from information_schema.statements_summary where plan_cache_unqualified > 0",
        );
        assert!(
            rows.iter().any(|row| row[0] == digest && row[3] == reason),
            "missing {digest} / {reason} in {rows:?}"
        );
    }
    env.close();
}

#[test]
// 预处理语句首次生成计划不算命中，后续复用应累加命中并标记仍在缓存中。
fn test_performance_schema_for_plan_cache() {
    let mut fx = setup();
    let env = &mut fx.env;
    env.must_exec("set global tidb_enable_stmt_summary = 0");
    env.must_exec("set global tidb_enable_stmt_summary = 1");
    env.must_exec("use test");
    env.must_exec("create table t(a int)");
    env.record_executed(
        "select * from t",
        "select * from `t`",
        RecordOpts {
            prepared: true,
            from_cache: false,
            can_cache: true,
            ..RecordOpts::default()
        },
    );
    let rows = env.must_query(
        "select plan_cache_hits, plan_in_cache from information_schema.statements_summary where digest_text='select * from `t`'",
    );
    assert_eq!(rows[0], vec!["0".to_owned(), "0".to_owned()]);
    for _ in 0..3 {
        env.record_executed(
            "select * from t",
            "select * from `t`",
            RecordOpts {
                prepared: true,
                from_cache: true,
                can_cache: true,
                ..RecordOpts::default()
            },
        );
    }
    let rows = env.must_query(
        "select plan_cache_hits, plan_in_cache from information_schema.statements_summary where digest_text='select * from `t`'",
    );
    assert_eq!(rows[0], vec!["3".to_owned(), "1".to_owned()]);
    env.close();
}

#[test]
fn port_70970592ab_memory_sample_and_persisted_log() {
    use astersql_util_stmtsummary_v2::{Config, NewStmtSummary, QuerySampleTextStr};
    struct Restore(&'static str);
    impl Drop for Restore {
        fn drop(&mut self) {
            astersql_errors::RedactLogEnabled.Store(self.0);
        }
    }
    let _restore = Restore(astersql_errors::RedactLogEnabled.Load());
    astersql_errors::RedactLogEnabled.Store("ON");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("statements.log");
    let summary = NewStmtSummary(&Config {
        Filename: path.to_str().unwrap().into(),
        ..Default::default()
    })
    .unwrap();
    let sql = "select * from sample_redaction where a = 'unique_secret_42'";
    let normalized = "select * from `sample_redaction` where `a` = ?";
    let mut info = GenerateStmtExecInfo4Test("port44-secret");
    info.StmtCtx.OriginalSQL = sql.into();
    info.NormalizedSQL = normalized.into();
    summary.Add(&info);
    let columns = [DigestStr, QuerySampleTextStr].map(|name| {
        let mut c = model::ColumnInfo::default();
        c.Name.O = name.into();
        c
    });
    let reader = NewMemReader(
        Some(summary.as_ref()),
        &columns,
        "",
        UTC,
        None,
        false,
        None,
        vec![],
    );
    let rows = reader.Rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].GetString(), "port44-secret");
    assert_eq!(rows[0][1].GetString(), sql);
    summary.Close();
    let data = std::fs::read_to_string(path).unwrap();
    let records: Vec<serde_json::Value> = data
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let record = records
        .iter()
        .find(|r| r["digest"] == "port44-secret")
        .expect("sample must be written");
    assert_eq!(record["sample_sql"], normalized);
    assert!(
        !record["sample_sql"]
            .as_str()
            .unwrap()
            .contains("unique_secret_42")
    );
    assert_eq!(rows[0][1].GetString(), sql);
}

mod prepared_history {
    use astersql_executor::stmtsummary::{
        StatementsSummaryExtractor as ExecutorExtractor, buildTimeRanges,
    };
    use astersql_expression::{
        CNFExprs, Column, Constant, EvalBool, NewFunction, NewSchema, ParamMarker, Schema, ast,
        chunk, exprctx::BuildContext, mysql, types,
    };
    use astersql_expression_exprstatic as exprstatic;
    use astersql_planner_core::StatementsSummaryExtractor;
    use astersql_testkit_testfailpoint::{enable_concurrent_call, enable_value_call};
    use astersql_util_stmtsummary_v2::{
        DigestStr, ExecCountStr, HistoryReader, NewHistoryReader, StmtTimeRange,
        SummaryBeginTimeStr, SummaryEndTimeStr, logFileTimeFormat, model, setStmtSummaryFilename,
    };
    use chrono::{DateTime, Local, Utc};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    };

    const BEGIN: i64 = 1_672_106_400;
    const SCAN_FILE: &str =
        "github.com/pingcap/tidb/pkg/util/stmtsummary/v2/stmtSummaryHistoryScanFile";
    const PARSE_RECORD: &str =
        "github.com/pingcap/tidb/pkg/util/stmtsummary/v2/stmtSummaryHistoryParseRecord";

    struct HistoryFixture {
        _scan_hook: astersql_testkit_testfailpoint::ValueCallGuard,
        _parse_hook: astersql_testkit_testfailpoint::ConcurrentCallGuard,
        scans: Arc<AtomicUsize>,
        parses: Arc<AtomicUsize>,
        _directory: tempfile::TempDir,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl HistoryFixture {
        fn new(windows: &[(i64, i64, &str)]) -> Self {
            let guard = crate::harness::test_guard();
            let directory = tempfile::tempdir().unwrap();
            setStmtSummaryFilename(directory.path().join("tidb-statements.log"));
            for (i, &(start, end, digest)) in windows.iter().enumerate() {
                let time = DateTime::from_timestamp(end, i as u32 * 1_000_000).unwrap();
                let suffix = time.with_timezone(&Local).format(logFileTimeFormat);
                let path = directory
                    .path()
                    .join(format!("tidb-statements-{suffix}.log"));
                let content = serde_json::json!({"begin": start, "end": end, "digest": digest, "exec_count": 1});
                std::fs::write(path, format!("{content}\n")).unwrap();
            }
            let scans = Arc::new(AtomicUsize::new(0));
            let scan_count = Arc::clone(&scans);
            let scan_hook = enable_value_call(SCAN_FILE, move |_| {
                scan_count.fetch_add(1, Relaxed);
            });
            let parses = Arc::new(AtomicUsize::new(0));
            let parse_count = Arc::clone(&parses);
            let parse_hook = enable_concurrent_call(PARSE_RECORD, move || {
                parse_count.fetch_add(1, Relaxed);
            });
            Self {
                _scan_hook: scan_hook,
                _parse_hook: parse_hook,
                scans,
                parses,
                _directory: directory,
                _guard: guard,
            }
        }

        fn read(
            &self,
            query: &PreparedHistory,
            ctx: &exprstatic::ExprContext,
            prune: bool,
        ) -> (Vec<(String, i64)>, usize, usize) {
            let mut plan = StatementsSummaryExtractor::default();
            if prune {
                plan.ExtractTimePredicates(ctx, &query.schema, &query.names, &query.predicates.0);
            }
            assert!(!plan.SkipRequest);
            let executor = ExecutorExtractor::from(plan);
            let time_ranges = buildTimeRanges(executor.coarse_time_range)
                .unwrap_or_default()
                .into_iter()
                .map(|range| StmtTimeRange {
                    Begin: range.begin,
                    End: range.end,
                })
                .collect();
            let columns = [
                SummaryBeginTimeStr,
                SummaryEndTimeStr,
                DigestStr,
                ExecCountStr,
            ]
            .map(|name| {
                let mut column = model::ColumnInfo::default();
                column.Name.O = name.into();
                column
            });
            self.scans.store(0, Relaxed);
            self.parses.store(0, Relaxed);
            let mut reader = NewHistoryReader(
                &columns,
                "",
                ctx.GetEvalCtx().Location(),
                None,
                true,
                None,
                time_ranges,
                2,
            )
            .unwrap();
            let rows = query.exact_rows(ctx, &mut reader);
            reader.Close().unwrap();
            (rows, self.scans.load(Relaxed), self.parses.load(Relaxed))
        }

        fn compare(
            &self,
            query: &PreparedHistory,
            ctx: &exprstatic::ExprContext,
            expected: &[&str],
        ) -> (usize, usize) {
            let (baseline, _, _) = self.read(query, ctx, false);
            let expected: Vec<_> = expected
                .iter()
                .map(|digest| (digest.to_string(), 1))
                .collect();
            assert_eq!(baseline, expected);
            let (actual, scans, parses) = self.read(query, ctx, true);
            assert_eq!(actual, baseline);
            (scans, parses)
        }
    }

    fn execution(
        zone: chrono_tz::Tz,
        cache: bool,
        args: &[types::Datum],
    ) -> exprstatic::ExprContext {
        let eval = Arc::new(exprstatic::NewEvalContext(vec![
            exprstatic::WithLocation(zone),
            exprstatic::WithParamList(args.to_vec()),
        ]));
        let ctx = exprstatic::NewExprContext(vec![exprstatic::WithEvalCtx(eval)]);
        if !cache {
            ctx.SetSkipPlanCache("prepared plan cache disabled for this test");
        }
        ctx
    }

    struct PreparedHistory {
        schema: Schema,
        names: types::NameSlice,
        predicates: CNFExprs,
    }

    impl PreparedHistory {
        fn new(
            ctx: &exprstatic::ExprContext,
            filters: &[(usize, &str)],
            args: &[types::Datum],
        ) -> Self {
            let datetime = types::NewFieldType(mysql::TypeDatetime);
            let columns = [0, 1].map(|index| {
                let mut column = Column::default();
                column.UniqueID = index + 1;
                column.Index = index as isize;
                column.RetType = Some(datetime.as_ref().clone());
                column
            });
            let names = types::NameSlice(
                [SummaryBeginTimeStr, SummaryEndTimeStr]
                    .map(|name| {
                        Some(Arc::new(types::FieldName {
                            ColName: ast::NewCIStr(name),
                            ..Default::default()
                        }))
                    })
                    .into(),
            );
            let predicates = filters
                .iter()
                .zip(args)
                .enumerate()
                .map(|(parameter, ((column, op), value))| {
                    let mut marker = Constant::with_type(
                        value.clone(),
                        *types::NewFieldType(mysql::TypeUnspecified),
                    );
                    marker.ParamMarker = Some(ParamMarker::new(parameter));
                    let bound = NewFunction(
                        ctx,
                        ast::FromUnixTime,
                        datetime.as_ref().clone(),
                        vec![Box::new(marker)],
                    )
                    .unwrap();
                    NewFunction(
                        ctx,
                        op,
                        *types::NewFieldType(mysql::TypeTiny),
                        vec![Box::new(columns[*column].clone()), bound],
                    )
                    .unwrap()
                })
                .collect();
            Self {
                schema: NewSchema(columns.into()),
                names,
                predicates: CNFExprs(predicates),
            }
        }

        fn exact_rows(
            &self,
            ctx: &exprstatic::ExprContext,
            reader: &mut HistoryReader,
        ) -> Vec<(String, i64)> {
            let mut counts = std::collections::BTreeMap::new();
            let eval = BuildContext::GetEvalCtx(ctx);
            let mut times =
                chunk::NewChunkWithCapacity(vec![*types::NewFieldType(mysql::TypeDatetime); 2], 1);
            while let Some(batch) = reader.Rows().unwrap() {
                for row in batch {
                    times.Reset();
                    times.AppendDatum(0, &row[0]);
                    times.AppendDatum(1, &row[1]);
                    if EvalBool(eval, &self.predicates, times.GetRow(0)).unwrap().0 {
                        *counts.entry(row[2].GetString()).or_default() += row[3].GetInt64();
                    }
                }
            }
            counts.into_iter().collect()
        }
    }

    fn ints(first: i64, second: i64) -> [types::Datum; 2] {
        [types::NewIntDatum(first), types::NewIntDatum(second)]
    }

    #[test]
    fn TestStmtSummaryHistoryPreparedTimeRange() {
        let digests = ["window0", "window1", "window2"];
        let windows = std::array::from_fn::<_, 3, _>(|index| {
            let start = BEGIN + index as i64 * 3600;
            (start, start + 600, digests[index])
        });
        let history = HistoryFixture::new(&windows);
        let overlap = [(0, ast::LE), (1, ast::GE)];
        for cache in [true, false] {
            for zone in [chrono_tz::UTC, chrono_tz::Asia::Tokyo] {
                let seed = ints(BEGIN + 600, BEGIN);
                let prepared =
                    PreparedHistory::new(&execution(zone, cache, &seed), &overlap, &seed);
                for i in [1, 0, 2, 1] {
                    let (start, end, digest) = windows[i];
                    for args in [ints(end, start), ints(end, end)] {
                        let context = execution(zone, cache, &args);
                        let (_, scans, parses) = history.read(&prepared, &context, false);
                        assert_eq!((scans, parses), (3, 3));
                        assert_eq!(history.compare(&prepared, &context, &[digest]), (1, 1));
                    }
                }
                let no_overlap = execution(zone, cache, &ints(BEGIN - 1, BEGIN - 600));
                assert_eq!(history.compare(&prepared, &no_overlap, &[]), (0, 0));
                let crossed = execution(zone, cache, &ints(BEGIN, BEGIN + 7200));
                history.compare(&prepared, &crossed, &[]);
                let nulls = execution(
                    zone,
                    cache,
                    &[types::Datum::default(), types::Datum::default()],
                );
                history.compare(&prepared, &nulls, &[]);
                let rebound = execution(zone, cache, &seed);
                assert_eq!(history.compare(&prepared, &rebound, &["window0"]), (1, 1));
                let text_args =
                    seed.map(|value| types::NewStringDatum(value.GetInt64().to_string()));
                history.compare(&prepared, &execution(zone, cache, &text_args), &["window0"]);
                let unbounded = PreparedHistory::new(&rebound, &[], &[]);
                assert_eq!(history.compare(&unbounded, &rebound, &digests), (3, 3));
            }
            let start = types::NewStringDatum(format!("{BEGIN}.000500"));
            let strict = [(0, ast::LT), (1, ast::GT)];
            for (filters, args, expected, counts) in [
                (
                    &overlap[..],
                    ints(BEGIN + 100, BEGIN + 500).to_vec(),
                    &digests[..1],
                    (3, 3),
                ),
                (
                    &strict[..],
                    ints(BEGIN + 300, BEGIN + 300).to_vec(),
                    &digests[..1],
                    (1, 1),
                ),
                (
                    &[(0, ast::LT), (1, ast::GE)],
                    vec![start.clone(), types::NewIntDatum(BEGIN)],
                    &digests[..1],
                    (1, 1),
                ),
                (
                    &[(0, ast::LT), (1, ast::GE)],
                    vec![start.clone(), types::NewIntDatum(BEGIN - 1)],
                    &digests[..1],
                    (1, 1),
                ),
                (
                    &[(0, ast::LE), (1, ast::GT)],
                    vec![start, types::NewIntDatum(BEGIN - 600)],
                    &digests[..1],
                    (1, 1),
                ),
                (
                    &overlap[..1],
                    vec![types::NewIntDatum(32_536_771_199)],
                    &digests[..],
                    (3, 3),
                ),
                (
                    &overlap[..],
                    ints(32_536_771_199, BEGIN + 3600).to_vec(),
                    &digests[1..],
                    (2, 2),
                ),
            ] {
                let context = execution(chrono_tz::UTC, cache, &args);
                let query = PreparedHistory::new(&context, filters, &args);
                assert_eq!(
                    history.compare(&query, &context, expected),
                    counts,
                    "{filters:?} {expected:?}"
                );
            }
        }
    }

    #[test]
    fn TestStmtSummaryHistoryPreparedTimeRangeDST() {
        for (zone, first, second) in [
            (
                chrono_tz::America::New_York,
                "2024-11-03T05:30:00Z",
                "2024-11-03T06:30:00Z",
            ),
            (
                chrono_tz::Australia::Lord_Howe,
                "2024-04-06T14:45:00Z",
                "2024-04-06T15:15:00Z",
            ),
        ] {
            let first = first.parse::<DateTime<Utc>>().unwrap().timestamp();
            let second = second.parse::<DateTime<Utc>>().unwrap().timestamp();
            let history = HistoryFixture::new(&[
                (first - 60, first + 60, "fold0"),
                (second - 60, second + 60, "fold1"),
            ]);
            let filters = [(0, ast::LE), (1, ast::GE)];
            for cache in [true, false] {
                for selected in [&filters[..], &filters[..1], &filters[1..]] {
                    let seed = vec![types::NewIntDatum(first); selected.len()];
                    let query =
                        PreparedHistory::new(&execution(zone, cache, &seed), selected, &seed);
                    for (end, start) in [
                        (first, first),
                        (second, second),
                        (first + 300, second - 300),
                    ] {
                        let params: Vec<_> = selected
                            .iter()
                            .map(|(index, _)| types::NewIntDatum([end, start][*index]))
                            .collect();
                        let context = execution(zone, cache, &params);
                        assert_eq!(
                            history.compare(&query, &context, &["fold0", "fold1"]),
                            (2, 2)
                        );
                    }
                }
            }
        }
    }
}
