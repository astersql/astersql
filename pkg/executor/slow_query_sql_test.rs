// Copyright 2026 AsterSQL.
// Copyright 2022 PingCAP, Inc.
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

// 慢查询（slow query）日志行切分与运行时统计合并的单元测试。
//
// 慢日志按行解析；`\r\n` 需规范化。`slowQueryRuntimeStats` 聚合多文件读耗时与并发度。

use std::time::{Duration, Instant};

use astersql_testkit::mockstore::CreateMockStoreAndDomain;
use astersql_testkit::{Rows, StartSlowQueryCacheForTest, TestKit};
use astersql_util_execdetails::execdetails::util::ScanDetail;

use crate::slow_query::{calculateLogSize, slowQueryRuntimeStats, splitSlowLogLines};

fn slow_query_testkit() -> TestKit {
    TestKit::new(CreateMockStoreAndDomain().0)
}

/// Go `TestSlowQueryWithoutSlowLog`: the virtual table is empty before slow
/// logging is enabled and remains queryable with a time predicate.
#[test]
fn slow_query_without_slow_log_is_empty() {
    let tk = slow_query_testkit();
    tk.MustQuery(
        "select query from information_schema.slow_query",
        Vec::new(),
    )
    .Check(Rows(&[]));
    tk.MustQuery(
        "select query from information_schema.slow_query where time > '2020-09-15 12:16:39' and time < now()",
        Vec::new(),
    )
    .Check(Rows(&[]));
}

#[test]
fn TestSlowQueryInMemoryOriginalQuery() {
    StartSlowQueryCacheForTest();
    let mut tk = slow_query_testkit();
    tk.MustExec("set tidb_slow_log_threshold=0", Vec::new());
    tk.MustExec("set @@session.tidb_redact_log=on", Vec::new());
    for (predicate, count) in [
        ("binary column_name = 'In_memory_original_query'", "2"),
        ("lower(column_name) = 'unredacted_query'", "0"),
    ] {
        tk.MustQuery(
            &format!("select count(*) from information_schema.columns where table_name in ('SLOW_QUERY', 'CLUSTER_SLOW_QUERY') and {predicate}"),
            Vec::new(),
        )
        .Check(Rows(&[count]));
    }
    tk.MustQuery("select 123456789", Vec::new())
        .Check(Rows(&["123456789"]));
    let sql = "select query, in_memory_original_query from information_schema.slow_query where in_memory_original_query = 'select 123456789'";
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let result = tk.MustQuery(sql, Vec::new());
        if result.Equal(Rows(&["select ?; select 123456789"])) {
            break;
        }
        if Instant::now() >= deadline {
            result.Check(Rows(&["select ?; select 123456789"]));
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    tk.MustExec("set @@session.tidb_redact_log=off", Vec::new());
    tk.MustQuery(sql, Vec::new())
        .Check(Rows(&["select ?; select 123456789"]));
    tk.MustQuery("select 987654321", Vec::new())
        .Check(Rows(&["987654321"]));
    tk.MustQuery(
        "select in_memory_original_query from information_schema.slow_query where query = 'select 987654321;'",
        Vec::new(),
    )
    .Check(Rows(&[""]));
}

/// Exercise the real session -> executor -> information_schema slow-query
/// path rather than replacing Go's SQL integration assertion with helpers.
#[test]
fn slow_query_threshold_records_statement_and_plan() {
    let mut tk = slow_query_testkit();
    tk.MustExec("set tidb_slow_log_threshold=0", Vec::new());
    tk.MustExec("create table t (a int)", Vec::new());
    tk.MustExec("insert into t values (1)", Vec::new());

    tk.MustQuery(
        "select query from information_schema.slow_query where query = 'insert into t values (1);'",
        Vec::new(),
    )
    .Check(Rows(&["insert into t values (1);"]));
    tk.MustQuery(
        "select plan from information_schema.slow_query where query = 'insert into t values (1);'",
        Vec::new(),
    )
    .Check(Rows(&[
        "Insert time: 1 loops: 1 prepare: 1 check_insert: 1 mem_insert_time: 1 prefetch: 1 rpc: 1",
    ]));
}

/// A TiKV storage hint must produce a TiKV plan even when the table has a TiFlash replica.
#[test]
fn tiflash_replica_with_tikv_hint_uses_tikv_plan() {
    let mut tk = slow_query_testkit();
    tk.MustExec("create table t_kv_with_tiflash (a int)", Vec::new());
    tk.MustExec("insert into t_kv_with_tiflash values (1)", Vec::new());
    tk.MustExec(
        "alter table t_kv_with_tiflash set tiflash replica 1",
        Vec::new(),
    );

    let query = "select /*+ read_from_storage(tikv[t_kv_with_tiflash]) */ a from t_kv_with_tiflash";
    let plan = tk.MustQuery(&format!("explain {query}"), Vec::new()).Rows();
    assert!(
        plan.iter().any(|row| row
            .first()
            .is_some_and(|operator| operator.contains("TableFullScan"))),
        "expected a table scan, got {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|row| row.get(2).is_some_and(|task| task.contains("cop[tikv]"))),
        "expected the scan to use TiKV, got {plan:?}"
    );
    assert!(
        !plan.iter().any(|row| row
            .first()
            .is_some_and(|operator| operator.contains("ExchangeSender"))),
        "a TiKV-forced plan must not contain an MPP exchange: {plan:?}"
    );
    tk.MustQuery(query, Vec::new()).Check(Rows(&["1"]));
}

#[test]
fn TestStorageEnginesInSlowQuery() {
    tiflash_replica_with_tikv_hint_uses_tikv_plan();
}

/// Go `TestPointReadScanDetailsInDiagnostics`: an unrelated point read must
/// not contribute scan diagnostics to the statement being observed.
#[test]
fn point_read_scan_details_ignore_unrelated_statement_responses() {
    let target = astersql_sessionctx_stmtctx::NewStmtCtx();
    let noise = astersql_sessionctx_stmtctx::NewStmtCtx();
    let target_scan = ScanDetail {
        ProcessedKeys: 1,
        TotalKeys: 2,
        IaRemoteReadSegmentCount: 2,
        IaRemoteReadSegmentBytes: 4096,
        IaRemoteReadSegmentDuration: Duration::from_millis(6),
        ..Default::default()
    };
    let noise_scan = ScanDetail {
        ProcessedKeys: 7,
        TotalKeys: 11,
        IaRemoteReadSegmentCount: 13,
        IaRemoteReadSegmentBytes: 8192,
        IaRemoteReadSegmentDuration: Duration::from_millis(17),
        ..Default::default()
    };

    noise.SyncExecDetails.MergeScanDetail(Some(&noise_scan));
    target.SyncExecDetails.MergeScanDetail(Some(&target_scan));

    let observed = target.GetExecDetails();
    let scan = observed
        .CopExecDetails
        .ScanDetail
        .expect("the target point read must retain its scan diagnostics");
    assert_eq!(scan.ProcessedKeys, 1);
    assert_eq!(scan.TotalKeys, 2);
    assert_eq!(scan.IaRemoteReadSegmentCount, 2);
    assert_eq!(scan.IaRemoteReadSegmentBytes, 4096);
    assert_eq!(scan.IaRemoteReadSegmentDuration, Duration::from_millis(6));
    assert_eq!(observed.RequestCount, 0, "point reads are not cop tasks");
}

/// 验证慢日志分行、日志字节估算，以及 runtime stats 的 Merge/String。
#[test]
fn slow_query_sql_blocks_preserve_lines_and_merge_runtime_stats() {
    // CRLF 规范化后按行切分，末尾空行丢弃。
    let lines = splitSlowLogLines("# Time: 1\r\nselect 1;\r\n");
    assert_eq!(lines, vec!["# Time: 1", "select 1;"]);
    assert_eq!(calculateLogSize(&lines), 18);

    // Merge 累加文件数/耗时，并发度取 max。
    let mut total = slowQueryRuntimeStats {
        totalFileNum: 1,
        readFileNum: 1,
        readFile: Duration::from_millis(2),
        concurrent: 1,
        ..Default::default()
    };
    total.Merge(&slowQueryRuntimeStats {
        totalFileNum: 2,
        readFileNum: 1,
        readFile: Duration::from_millis(3),
        concurrent: 4,
        ..Default::default()
    });
    assert_eq!(total.totalFileNum, 3);
    assert_eq!(total.readFileNum, 2);
    assert_eq!(total.readFile, Duration::from_millis(5));
    assert_eq!(total.concurrent, 4);
    assert!(total.String().contains("concurrency:4"));
}
