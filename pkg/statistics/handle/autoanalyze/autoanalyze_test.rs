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

// Ports of `pkg/statistics/handle/autoanalyze/autoanalyze_test.go`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, SystemTime};

use astersql_statistics::{ResetAutoAnalyzeMinCnt, SetAutoAnalyzeMinCnt};
use astersql_statistics_handle_autoanalyze_priorityqueue as queue;
use astersql_testkit::mockstore::{AnalyzeStatsStore, CreateMockStoreAndDomain};
use astersql_testkit::{Database, TestKit};
use astersql_testkit_testsetup::SetupForCommonTest;

use crate::*;

/// 保证 SetupForCommonTest 只执行一次。
static COMMON_SETUP: Once = Once::new();

/// 持有 mock 数据库，Drop 时关闭并等待会话 worker。
struct TestGuard {
    database: Arc<dyn Database>,
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        self.database
            .close()
            .expect("close canonical test database and join its session worker");
    }
}

/// Same-path harness as Go `testkit.CreateMockStoreAndDomain` + `NewTestKit`.
/// 创建 mock store/domain 与 TestKit（对应 Go CreateMockStoreAndDomain）。
fn new_mock_store_and_domain() -> (TestKit, Arc<AnalyzeStatsStore>, TestGuard) {
    COMMON_SETUP.call_once(SetupForCommonTest);
    let (store, _domain) = CreateMockStoreAndDomain();
    let guard = TestGuard {
        database: store.clone(),
    };
    (TestKit::new(store.clone()), store, guard)
}

/// Go `statistics.AutoAnalyzeMinCnt = 0` with the deferred restore.
/// 临时设置 AutoAnalyzeMinCnt，Drop 时恢复（对应 Go 的 deferred restore）。
struct AutoAnalyzeMinCntGuard {
    _lock: MutexGuard<'static, ()>,
}

impl AutoAnalyzeMinCntGuard {
    fn set(value: i64) -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        SetAutoAnalyzeMinCnt(value);
        Self { _lock: lock }
    }
}

impl Drop for AutoAnalyzeMinCntGuard {
    fn drop(&mut self) {
        ResetAutoAnalyzeMinCnt();
    }
}

#[derive(Default)]
/// 内存假 JobStore：记录 executed SQL，并返回预设的过期作业/存活实例。
struct FakeJobStore {
    stale_for_instance: Vec<(u64, Option<u64>)>,
    stale: Vec<(u64, String)>,
    live: HashSet<String>,
    executed: Vec<(String, Vec<SqlValue>)>,
}

impl JobStore for FakeJobStore {
    fn execute(&mut self, sql: &str, args: &[SqlValue]) -> Result<(), Error> {
        self.executed.push((sql.to_owned(), args.to_vec()));
        Ok(())
    }

    fn last_insert_id(&mut self) -> Result<u64, Error> {
        Ok(1)
    }

    fn stale_jobs_for_instance(
        &mut self,
        _instance: &str,
    ) -> Result<Vec<(u64, Option<u64>)>, Error> {
        Ok(self.stale_for_instance.clone())
    }

    fn stale_jobs(&mut self) -> Result<Vec<(u64, String)>, Error> {
        Ok(self.stale.clone())
    }

    fn live_instances(&mut self) -> Result<HashSet<String>, Error> {
        Ok(self.live.clone())
    }
}

/// 将字符串切片转为 Text 绑定参数列表。
fn text_args(args: &[&str]) -> Vec<SqlValue> {
    args.iter()
        .map(|value| SqlValue::Text(value.to_string()))
        .collect()
}

// test_cleanup_corrupted_analyze_jobs_on_current_instance 对应 Go 的
// TestCleanupCorruptedAnalyzeJobsOnCurrentInstance：process_id 为空或不在运行集合中的 job 会被批量更新。
#[test]
fn test_cleanup_corrupted_analyze_jobs_on_current_instance() {
    let mut store = FakeJobStore {
        stale_for_instance: vec![(1, Some(1)), (2, None), (3, Some(3))],
        ..Default::default()
    };

    let running = HashSet::from([3u64, 4u64]);
    let ids =
        cleanup_corrupted_jobs_on_current_instance(&mut store, "127.0.0.1:4000", &running).unwrap();
    assert_eq!(vec![1u64], ids);
    assert_eq!(
        store.executed,
        vec![(BATCH_UPDATE_ANALYZE_JOB_SQL.to_string(), text_args(&["1"]),)]
    );

    store.executed.clear();
    let running = HashSet::new();
    let ids =
        cleanup_corrupted_jobs_on_current_instance(&mut store, "127.0.0.1:4000", &running).unwrap();
    assert_eq!(vec![1u64, 3u64], ids);
    assert_eq!(
        store.executed,
        vec![(
            BATCH_UPDATE_ANALYZE_JOB_SQL.to_string(),
            text_args(&["1,3"]),
        )]
    );
}

// test_cleanup_corrupted_analyze_jobs_on_dead_instances 对应 Go 的
// TestCleanupCorruptedAnalyzeJobsOnDeadInstances：实例列表中不存在的 analyze job 会被清理。
#[test]
fn test_cleanup_corrupted_analyze_jobs_on_dead_instances() {
    let mut store = FakeJobStore {
        stale: vec![
            (1, "127.0.0.1:4000".to_string()),
            (2, "10.0.0.1:4000".to_string()),
            (3, "127.0.0.1:4000".to_string()),
        ],
        live: HashSet::from(["127.0.0.1:4000".to_string(), "127.0.0.2:4000".to_string()]),
        ..Default::default()
    };

    let ids = cleanup_corrupted_jobs_on_dead_instances(&mut store).unwrap();
    assert_eq!(vec![2u64], ids);
    assert_eq!(
        store.executed,
        vec![(BATCH_UPDATE_ANALYZE_JOB_SQL.to_string(), text_args(&["2"]),)]
    );
}

// test_cleanup_corrupted_analyze_jobs_no_op_when_nothing_stale 补充覆盖：无过期 job 时不应发出任何 SQL。
#[test]
fn test_cleanup_corrupted_analyze_jobs_no_op_when_nothing_stale() {
    let mut store = FakeJobStore::default();
    let ids =
        cleanup_corrupted_jobs_on_current_instance(&mut store, "127.0.0.1:4000", &HashSet::new())
            .unwrap();
    assert!(ids.is_empty());
    assert!(store.executed.is_empty());

    let ids = cleanup_corrupted_jobs_on_dead_instances(&mut store).unwrap();
    assert!(ids.is_empty());
    assert!(store.executed.is_empty());
}

#[test]
fn test_auto_analyze_locked_table() {
    let (mut tk, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    let _min = AutoAnalyzeMinCntGuard::set(0);
    tk.MustExec("create table t (a int)", Vec::new());
    tk.MustExec("insert into t values (1)", Vec::new());
    tk.MustExec("flush stats_delta *.*", Vec::new());
    domain.update_stats().unwrap();
    tk.MustExec("lock stats t", Vec::new());
    assert!(!domain.try_handle_auto_analyze().unwrap());
    tk.MustExec("unlock stats t", Vec::new());
    assert!(domain.try_handle_auto_analyze().unwrap());
}

fn disable_auto_analyze_case(options: &str) {
    let (mut tk, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    let _min = AutoAnalyzeMinCntGuard::set(0);
    domain.set_auto_analyze_ratio(0.0).unwrap();
    tk.MustExec(
        &format!("set global tidb_analyze_column_options='{options}'"),
        Vec::new(),
    );
    tk.MustExec("create table t (a int)", Vec::new());
    tk.MustExec("insert into t values (1)", Vec::new());
    tk.MustExec("flush stats_delta *.*", Vec::new());
    domain.update_stats().unwrap();
    assert!(domain.try_handle_auto_analyze().unwrap());
    tk.MustExec("insert into t values (2), (3)", Vec::new());
    tk.MustExec("flush stats_delta *.*", Vec::new());
    assert!(!domain.try_handle_auto_analyze().unwrap());
    tk.MustExec("create index ia on t(a)", Vec::new());
    assert!(domain.try_handle_auto_analyze().unwrap());
}

#[test]
fn test_disable_auto_analyze() {
    disable_auto_analyze_case("PREDICATE");
}

#[test]
fn test_disable_auto_analyze_with_analyze_all_columns_options() {
    disable_auto_analyze_case("ALL");
}

fn missing_index_job() -> Box<dyn queue::AnalysisJob> {
    let factory =
        queue::NewAnalysisJobFactory(queue::SessionContext { analyze_version: 2 }, 0.6, 0);
    let stats = queue::TableStats {
        eligible: true,
        analyzed: true,
        stats_version: 2,
        realtime_count: 1001,
        analyze_row_count: 1001,
        ..Default::default()
    };
    let mut table = queue::TableInfo {
        id: 1,
        indices: vec![queue::IndexInfo {
            id: 10,
            is_public: true,
            is_columnar: true,
            ..Default::default()
        }],
    };
    assert!(
        factory
            .CreateNonPartitionedTableAnalysisJob(&table, Some(&stats))
            .is_none()
    );
    table.indices.push(queue::IndexInfo {
        id: 11,
        is_public: true,
        name: "idx".into(),
        ..Default::default()
    });
    factory
        .CreateNonPartitionedTableAnalysisJob(&table, Some(&stats))
        .expect("ordinary index triggers analysis")
}

#[test]
fn test_auto_analyze_with_vector_index() {
    let job = missing_index_job();
    let job = job
        .as_any()
        .downcast_ref::<queue::NonPartitionedTableAnalysisJob>()
        .unwrap();
    assert_eq!(job.IndexIDs.len(), 1);
    assert!(job.IndexIDs.contains_key(&11));
    let (sql, params) = job.GenSQLForAnalyzeIndex("idx");
    assert_eq!(sql, "analyze table %n.%n index %n");
    assert_eq!(params[2], "idx");
}

#[test]
fn test_auto_analyze_on_empty_table() {
    assert!(within_day_time_period(0, 1440 - 1, 720));
    assert!(!within_day_time_period(600, 605, 610));
    // 起止时间相同时窗口只在该分钟内打开。
    assert!(within_day_time_period(600, 600, 600));
    assert!(!within_day_time_period(600, 600, 601));

    let (start, end, open) = parse_auto_analyze_window("00:00", "23:59", 720).unwrap();
    assert_eq!((0, 1439, true), (start, end, open));
}

#[test]
fn test_auto_analyze_out_of_specified_time() {
    use astersql_statistics_handle_autoanalyze_refresher::{
        AnalysisExecutor, AnalysisJob, JobSource, Refresher, Worker,
    };

    struct MissingIndex(i64);
    impl JobSource for MissingIndex {
        fn initialize(&self) -> Result<Vec<AnalysisJob>, String> {
            Ok(vec![AnalysisJob {
                table_id: self.0,
                priority: 1,
                must_retry: false,
            }])
        }
        fn process_dml_changes(&self) -> Result<Vec<AnalysisJob>, String> {
            Ok(Vec::new())
        }
        fn desired_concurrency(&self) -> usize {
            1
        }
    }
    #[derive(Default)]
    struct Executed(Mutex<Vec<i64>>);
    impl AnalysisExecutor for Executed {
        fn analyze(&self, job: &AnalysisJob) -> Result<(), String> {
            self.0.lock().unwrap().push(job.table_id);
            Ok(())
        }
    }

    let source = Arc::new(MissingIndex(missing_index_job().GetTableID()));
    let executed = Arc::new(Executed::default());
    let refresher = Refresher::new(Worker::new(executed.clone(), 1), source);
    refresher.set_auto_analysis_time_window(600, 660).unwrap();
    assert!(!refresher.analyze_highest_priority_tables(720).unwrap());
    assert_eq!(refresher.len(), 1);
    assert!(executed.0.lock().unwrap().is_empty());
    assert!(refresher.analyze_highest_priority_tables(630).unwrap());
    refresher.wait_finished();
    assert_eq!(*executed.0.lock().unwrap(), vec![1]);
    refresher.close();
}

// test_parse_auto_analyze_window_rejects_invalid_time 补充覆盖 parse_hhmm 的错误路径。
#[test]
fn test_parse_auto_analyze_window_rejects_invalid_time() {
    assert!(parse_auto_analyze_window("24:00", "23:59", 0).is_err());
    assert!(parse_auto_analyze_window("00:00", "not-a-time", 0).is_err());
}

// test_ten_minutes_ago 覆盖 ten_minutes_ago。
#[test]
fn test_ten_minutes_ago() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    assert_eq!(
        SystemTime::UNIX_EPOCH + Duration::from_secs(400),
        ten_minutes_ago(now)
    );
}

#[test]
#[allow(non_snake_case)]
fn TestEnableAutoAnalyzePriorityQueue() {
    let (mut testkit, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    testkit.MustExec("create table t (a int)", Vec::new());
    testkit.MustExec("insert into t values (1)", Vec::new());
    // Simulate a pre-upgrade value in the Domain global variable cache.
    domain.set_global_system_variable("tidb_enable_auto_analyze_priority_queue", "OFF");
    testkit
        .MustQuery(
            "select @@global.tidb_enable_auto_analyze_priority_queue",
            Vec::new(),
        )
        .Check(vec![vec!["1".to_owned()]]);
    testkit.MustExec("flush stats_delta *.*", Vec::new());
    domain.update_stats().expect("StatsHandle.Update");
    let _min = AutoAnalyzeMinCntGuard::set(0);
    assert!(domain.try_handle_auto_analyze().expect("HandleAutoAnalyze"));
    // Try to set tidb_enable_auto_analyze_priority_queue to OFF, it should return error.
    let error = testkit
        .Exec(
            "SET GLOBAL tidb_enable_auto_analyze_priority_queue=OFF",
            Vec::new(),
        )
        .expect_err("disabling the priority queue is deprecated");
    assert_eq!(
        error.message(),
        "tidb_enable_auto_analyze_priority_queue has been deprecated and TiDB will always use \
         priority queue to schedule auto analyze"
    );
}

// go_test_auto_analyze_with_predicate_columns 对应 Go 的 TestAutoAnalyzeWithPredicateColumns：
// PREDICATE 模式下 auto analyze 只分析谓词列，并把列清单写进 mysql.analyze_jobs.job_info。
#[test]
fn go_test_auto_analyze_with_predicate_columns() {
    let (mut testkit, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    testkit.MustExec("create table t (a int, b int)", Vec::new());
    testkit.MustExec("insert into t values (1, 1)", Vec::new());
    testkit
        .MustQuery("select * from t where a > 0", Vec::new())
        .Check(vec![vec!["1".to_owned(), "1".to_owned()]]);
    domain
        .dump_col_stats_usage_to_kv()
        .expect("DumpColStatsUsageToKV");
    testkit.MustExec("flush stats_delta *.*", Vec::new());
    domain.update_stats().expect("StatsHandle.Update");
    let _min = AutoAnalyzeMinCntGuard::set(0);

    // Check column_stats_usage.
    let rows = testkit
        .MustQuery(
            "show column_stats_usage where db_name = 'test' and table_name = 't' \
             and last_used_at is not null",
            Vec::new(),
        )
        .Rows();
    assert_eq!(1, rows.len());
    assert_eq!("a", rows[0][3]);

    // Set tidb_analyze_column_options to PREDICATE.
    testkit.MustExec(
        "set global tidb_analyze_column_options='PREDICATE'",
        Vec::new(),
    );

    // Trigger auto analyze.
    assert!(domain.try_handle_auto_analyze().expect("HandleAutoAnalyze"));

    // Check analyze jobs.
    testkit
        .MustQuery(
            "select table_name, job_info from mysql.analyze_jobs order by id desc limit 1",
            Vec::new(),
        )
        .Check(vec![vec![
            "t".to_owned(),
            "auto analyze table column a with 256 buckets, 100 topn, 1 samplerate".to_owned(),
        ]]);
}

// go_test_table_analyzed 对应 Go 的 TestTableAnalyzed：Update/Clear/SetLease 之后
// GetPhysicalTableStats 仍能从存储读回 LastAnalyzeVersion。
#[test]
fn go_test_table_analyzed() {
    let (mut testkit, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    testkit.MustExec("create table t (a int, index idx(a))", Vec::new());
    testkit.MustExec("insert into t values (1)", Vec::new());

    let table_id = store
        .domain()
        .stats_table("test", "t")
        .expect("missing table test.t")
        .0
        .table_id;
    let handle = domain.stats_handle();
    let stats_context = domain.stats_context();
    let last_analyze_version = || {
        stats_context
            .physical_stats(table_id)
            .map(|stats| stats.last_analyze_version)
            .expect("physical statistics")
    };

    assert!(!(last_analyze_version() > 0));

    testkit.MustExec("analyze table t", Vec::new());
    assert!(last_analyze_version() > 0);

    handle.lock().expect("domain statistics handle").clear();
    let original_lease = handle.lock().expect("domain statistics handle").lease();
    // set it to non-zero so we will use load by need strategy
    domain
        .set_stats_lease(Duration::from_nanos(1))
        .expect("SetLease");
    domain.update_stats().expect("StatsHandle.Update");
    assert!(last_analyze_version() > 0);
    domain.set_stats_lease(original_lease).expect("SetLease");
}

// go_test_auto_analyze_skip_column_types 对应 Go 的 TestAutoAnalyzeSkipColumnTypes：
// tidb_analyze_skip_column_types 过滤掉的列不进入 job_info，索引列仍然保留。
#[test]
fn go_test_auto_analyze_skip_column_types() {
    let (mut testkit, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    testkit.MustExec(
        "create table t(a int, b int, c json, d text, e mediumtext, f blob, g mediumblob, \
         index idx(d(10)))",
        Vec::new(),
    );
    testkit.MustExec(
        "insert into t values (1, 2, null, 'xxx', 'yyy', null, null)",
        Vec::new(),
    );
    testkit.MustExec(
        "select * from t where a = 1 and b = 1 and c = '1'",
        Vec::new(),
    );
    testkit.MustExec("flush stats_delta *.*", Vec::new());
    domain.update_stats().expect("StatsHandle.Update");
    domain
        .dump_col_stats_usage_to_kv()
        .expect("DumpColStatsUsageToKV");
    testkit.MustExec(
        "set @@global.tidb_analyze_skip_column_types = 'json,blob,mediumblob,text,mediumtext'",
        Vec::new(),
    );

    let _min = AutoAnalyzeMinCntGuard::set(0);
    assert!(domain.try_handle_auto_analyze().expect("HandleAutoAnalyze"));
    testkit
        .MustQuery(
            "select job_info from mysql.analyze_jobs where job_info like '%auto analyze table%'",
            Vec::new(),
        )
        .Check(vec![vec![
            "auto analyze table all indexes, columns a, b, d with 256 buckets, 100 topn, \
             1 samplerate"
                .to_owned(),
        ]]);
}

#[test]
#[allow(non_snake_case)]
fn TestAutoAnalyzeHandlesEmptyExistenceMapInCache() {
    let (mut testkit, store, _guard) = new_mock_store_and_domain();
    let domain = store.domain();
    for sql in [
        "use test",
        "create table t(a int, b int)",
        "create table tp(a int, b int) partition by hash(a) partitions 2",
        "insert into t values (1,1),(2,2)",
        "insert into tp values (1,1),(2,2)",
        "flush stats_delta *.*",
    ] {
        testkit.MustExec(sql, Vec::new());
    }

    // DDL 尚未写入直方图，刷新后两张表都有统计元数据，但没有列或索引统计。
    domain.update_stats().expect("StatsHandle.Update");
    let handle = domain.stats_handle();
    for name in ["t", "tp"] {
        let (table, _) = domain.stats_table("test", name).expect("table metadata");
        let handle = handle.lock().expect("domain statistics handle");
        let stats = handle.cache().get(table.table_id).expect("cached stats");
        assert!(stats.columns.is_empty(), "{name}");
        assert!(stats.indexes.is_empty(), "{name}");
    }
    let _min = AutoAnalyzeMinCntGuard::set(0);
    assert!(domain.try_handle_auto_analyze().expect("HandleAutoAnalyze"));
}
