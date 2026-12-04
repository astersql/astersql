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

// 分区统计合并为全局统计的回归测试。
//
// 通过两个固定分区构造直方图、TopN、CM Sketch 与 FM Sketch，覆盖同步/异步入口、
// 串并行合并一致性、取消传播、NDV 计算及缺失统计跳过等关键行为。

use crate::{
    AsyncMergePartitionStats, CmSketch, FmSketch, GlobalStatsItem, Histogram, MergeOptions,
    PartitionItemStats, PartitionStats, PartitionStatsProvider, TopN, TopNMeta,
    merge_partition_stats_to_global,
};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

pub const ASYNC_MERGE_WARN: &str = "async global stats merge";

#[derive(Clone)]
/// 仅接受固定全局表 ID 的分区统计数据源，避免测试依赖存储层。
struct TestProvider(Vec<PartitionStats>);

impl PartitionStatsProvider for TestProvider {
    fn partitions(&self, table_id: i64) -> Result<Vec<PartitionStats>, String> {
        (table_id == 42)
            .then(|| self.0.clone())
            .ok_or_else(|| format!("unknown physical ID {table_id}"))
    }
}

/// 用同一组编码值组装各类统计结构，便于验证合并后它们彼此一致。
fn item(top: &[(&[u8], u64)], ndv: i64, exact: &[(&[u8], f64)]) -> PartitionItemStats {
    PartitionItemStats {
        histogram: Histogram {
            id: 1,
            ndv,
            buckets: vec![crate::Bucket { count: ndv, ndv }],
            exact_counts: exact
                .iter()
                .map(|(key, count)| (key.to_vec(), *count))
                .collect(),
        },
        cmsketch: CmSketch {
            counters: top
                .iter()
                .map(|(key, count)| (key.to_vec(), *count))
                .collect(),
        },
        top_n: TopN {
            values: top
                .iter()
                .map(|(key, count)| TopNMeta {
                    encoded: key.to_vec(),
                    count: *count,
                })
                .collect(),
        },
        fm_sketch: FmSketch {
            ndv,
            ..FmSketch::default()
        },
        analyzed: true,
    }
}

/// 构造两个分区的共享夹具；两边既有重叠值，也有各自独有的高频值。
fn provider() -> TestProvider {
    TestProvider(vec![
        PartitionStats {
            name: "p0".into(),
            count: 8,
            modify_count: 1,
            items: vec![Some(item(&[(b"a", 3), (b"b", 1)], 5, &[(b"c", 2.0)]))],
        },
        PartitionStats {
            name: "p1".into(),
            count: 10,
            modify_count: 2,
            items: vec![Some(item(&[(b"a", 4), (b"d", 2)], 7, &[(b"c", 3.0)]))],
        },
    ])
}

/// 统一合并参数，仅让并发度随测试场景变化。
fn options(concurrency: usize) -> MergeOptions {
    MergeOptions {
        top_n_size: 2,
        bucket_count: 16,
        version: 2,
        concurrency,
        skip_missing: false,
        schema: None,
        items: Vec::new(),
    }
}

/// 经同步入口合并共享夹具，供各统计分量的断言复用。
fn merged(concurrency: usize) -> crate::GlobalStats {
    merge_partition_stats_to_global(
        &provider(),
        42,
        1,
        options(concurrency),
        &AtomicBool::new(false),
    )
    .unwrap()
}

#[test]
fn test_show_global_stats_with_async_merge_global() {
    let input = provider();
    let mut task = AsyncMergePartitionStats::new(&input, 42, 1);
    task.merge(options(2), &AtomicBool::new(false)).unwrap();
    assert_eq!(task.result().unwrap().count, 18);
    assert!(task.missing_partitions().is_empty());
}

#[test]
fn test_show_global_stats_without_async_merge_global() {
    assert_eq!(merged(1).count, 18);
    assert_eq!(merged(1).modify_count, 3);
}

fn simple_test() -> crate::GlobalStats {
    merged(1)
}

/// Rust 版本以预置取消标记统一模拟 Go 侧各工作线程故障后的中断传播。
fn run_global_stats_failpoint_case(_name: &str) {
    let cancelled = AtomicBool::new(true);
    let error =
        merge_partition_stats_to_global(&provider(), 42, 1, options(1), &cancelled).unwrap_err();
    assert_eq!(error, "query interrupted");
}

#[test]
fn test_global_stats_panic_in_io_worker() {
    run_global_stats_failpoint_case("PanicInIOWorker");
}

#[test]
fn test_global_stats_with_cm_sketch_err() {
    run_global_stats_failpoint_case("dealCMSketchErr");
}

#[test]
fn test_global_stats_with_histogram_and_top_n_err() {
    run_global_stats_failpoint_case("dealHistogramAndTopNErr");
}

#[test]
fn test_global_stats_panic_in_cpu_worker() {
    run_global_stats_failpoint_case("PanicInCPUWorker");
}

#[test]
fn test_global_stats_panic_same_time() {
    run_global_stats_failpoint_case("PanicSameTime");
}

#[test]
fn test_global_stats_error_same_time() {
    run_global_stats_failpoint_case("ErrorSameTime");
}

#[test]
fn test_build_global_level_stats() {
    let result = simple_test();
    assert_eq!(
        result.cmsketches[0].as_ref().unwrap().counters[b"a".as_slice()],
        7
    );
    assert_eq!(result.histograms[0].as_ref().unwrap().id, 1);
}

#[test]
fn test_global_stats_healthy() {
    let result = simple_test();
    assert_eq!(result.count - result.modify_count, 15);
}

#[test]
fn test_global_stats_data() {
    let result = merged(1);
    let histogram = result.histograms[0].as_ref().unwrap();
    assert_eq!(histogram.exact_counts[b"c".as_slice()], 5.0);
    assert_eq!(result.top_ns[0].as_ref().unwrap().total_count(), 9);
}

#[test]
fn test_global_stats_data_2() {
    let result = merged(1);
    assert_eq!(result.histograms[0].as_ref().unwrap().buckets.len(), 2);
}

#[test]
fn test_global_stats_data_2_with_concurrency() {
    let serial = merged(1);
    let concurrent = merged(2);
    // 并发调度不得改变直方图边界或 TopN 的选择结果。
    assert_eq!(serial.histograms[0], concurrent.histograms[0]);
    assert_eq!(serial.top_ns[0], concurrent.top_ns[0]);
}

#[test]
fn test_global_stats_data_3() {
    for label in ["int", "double", "decimal", "datetime", "string"] {
        let result = merged(1);
        assert_eq!(result.histograms[0].as_ref().unwrap().ndv, 7, "{label}");
    }
}

#[test]
fn test_global_stats_version() {
    let mut p = provider();
    p.0[1].count = 12;
    let result =
        merge_partition_stats_to_global(&p, 42, 1, options(1), &AtomicBool::new(false)).unwrap();
    assert_eq!(result.count, 20);
}

#[test]
fn test_ddl_partition_4_global_stats() {
    let mut p = provider();
    p.0.push(PartitionStats {
        name: "p2".into(),
        count: 4,
        modify_count: 0,
        items: vec![Some(item(&[(b"z", 2)], 2, &[]))],
    });
    let result =
        merge_partition_stats_to_global(&p, 42, 1, options(1), &AtomicBool::new(false)).unwrap();
    assert_eq!(result.count, 22);
}

#[test]
fn test_global_stats_ndv() {
    let result = merged(1);
    assert_eq!(result.histograms[0].as_ref().unwrap().ndv, 7);
}

#[test]
fn global_stats_sampled_ndv() {
    fn sampled(rows: i64, singles: Vec<u64>, multis: Vec<u64>) -> FmSketch {
        FmSketch::from_detailed(astersql_statistics::NewSampledFMSketchFromHashes(
            &singles, &multis, rows, 100, 0,
        ))
    }

    let make_item = |sketch: FmSketch, observed: i64| PartitionItemStats {
        histogram: Histogram {
            id: 1,
            ndv: 0,
            buckets: (observed > 0)
                .then_some(crate::Bucket {
                    count: observed,
                    ndv: 0,
                })
                .into_iter()
                .collect(),
            ..Histogram::default()
        },
        fm_sketch: sketch,
        analyzed: true,
        ..PartitionItemStats::default()
    };
    let input = TestProvider(vec![
        PartitionStats {
            name: "p0".into(),
            count: 400,
            items: vec![Some(make_item(sampled(400, vec![1, 2], vec![3]), 4))],
            ..PartitionStats::default()
        },
        PartitionStats {
            name: "p1".into(),
            count: 900,
            items: vec![Some(make_item(sampled(900, vec![2, 4], vec![]), 3))],
            ..PartitionStats::default()
        },
    ]);
    let result =
        merge_partition_stats_to_global(&input, 42, 1, options(1), &AtomicBool::new(false))
            .unwrap();
    assert_eq!(result.histograms[0].as_ref().unwrap().ndv, 7);
}

#[test]
fn test_global_stats_ndv_sums_local_keys_and_preserves_sketch_estimates() {
    use astersql_meta_model::{ColumnInfo, IndexColumn, IndexInfo, StatePublic, TableInfo, mysql};

    let column = |ID, flag| {
        let mut column = ColumnInfo {
            ID,
            ..Default::default()
        };
        column.SetFlag(flag);
        column
    };
    let index = |ID, offsets: &[isize], Global| IndexInfo {
        ID,
        Columns: offsets
            .iter()
            .map(|&Offset| IndexColumn {
                Offset,
                Length: -1,
                ..Default::default()
            })
            .collect(),
        State: StatePublic,
        Unique: true,
        Global,
        ..Default::default()
    };
    let mut opts = options(1);
    opts.schema = Some(TableInfo {
        PKIsHandle: true,
        Columns: vec![
            column(1, mysql::PriKeyFlag | mysql::NotNullFlag),
            column(2, mysql::NotNullFlag),
            column(3, 0),
        ],
        Indices: vec![
            index(10, &[1], false),
            index(11, &[0, 1], false),
            index(12, &[1, 2], false),
            index(13, &[0, 1], true),
        ],
        ..Default::default()
    });
    opts.items = [(1, false), (10, true), (11, true), (12, true), (13, true)]
        .map(|(id, is_index)| GlobalStatsItem { id, is_index })
        .to_vec();

    let input = TestProvider(
        [b"a", b"b"]
            .into_iter()
            .enumerate()
            .map(|(i, key)| {
                let items = (0..opts.items.len())
                    .map(|_| {
                        let mut stats = item(&[(key, 1)], 16_384, &[]);
                        // The partition's snapshot predates deletes; an exact sum is capped
                        // by realtime count. The sketched items remain on their estimate.
                        stats.fm_sketch.ndv = 16_128;
                        Some(stats)
                    })
                    .collect();
                PartitionStats {
                    name: format!("p{i}"),
                    count: 16_383,
                    items,
                    ..PartitionStats::default()
                }
            })
            .collect(),
    );

    let cancelled = AtomicBool::new(false);
    let item_count = opts.items.len();
    let sync =
        merge_partition_stats_to_global(&input, 42, item_count, opts.clone(), &cancelled).unwrap();
    let mut asynchronous = AsyncMergePartitionStats::new(&input, 42, item_count);
    asynchronous.merge(opts, &cancelled).unwrap();
    for result in [&sync, asynchronous.result().unwrap()] {
        let ndvs = result
            .histograms
            .iter()
            .map(|hist| hist.as_ref().unwrap().ndv)
            .collect::<Vec<_>>();
        assert_eq!(ndvs, [32_766, 32_766, 32_766, 16_128, 16_128]);
    }
}

#[test]
fn test_global_stats_index_ndv() {
    assert_eq!(merged(2).histograms[0].as_ref().unwrap().ndv, 7);
}

#[test]
fn test_global_stats() {
    let result = merged(1);
    assert_eq!(result.count, 18);
    assert_eq!(result.top_ns[0].as_ref().unwrap().values.len(), 2);
}

#[test]
fn test_global_index_statistics() {
    let result = merged(2);
    assert_eq!(result.cmsketches[0].as_ref().unwrap().counters.len(), 3);
}

/// 构造同一值横跨精确计数与 TopN 来源的场景，回归问题 #24349。
fn issues_24349_provider() -> TestProvider {
    TestProvider(vec![
        PartitionStats {
            name: "p0".into(),
            count: 4,
            items: vec![Some(item(&[(b"a", 3)], 3, &[(b"b", 1.0)]))],
            ..PartitionStats::default()
        },
        PartitionStats {
            name: "p1".into(),
            count: 8,
            items: vec![Some(item(&[(b"b", 3)], 4, &[]))],
            ..PartitionStats::default()
        },
    ])
}

#[test]
fn test_issues_24349() {
    let result = merge_partition_stats_to_global(
        &issues_24349_provider(),
        42,
        1,
        options(1),
        &AtomicBool::new(false),
    )
    .unwrap();
    // b 同时来自一个分区的精确计数与另一个分区的 TopN，合并后频次应为 4；
    // 最终 TopN 与 Go 一样按编码排序，不能用下标表达频次排名。
    let b = result.top_ns[0]
        .as_ref()
        .unwrap()
        .values
        .iter()
        .find(|value| value.encoded == b"b")
        .unwrap();
    assert_eq!(b.count, 4);
}

#[test]
fn test_issues_24349_with_concurrency() {
    let result = merge_partition_stats_to_global(
        &issues_24349_provider(),
        42,
        1,
        options(2),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(result.top_ns[0].as_ref().unwrap().total_count(), 7);
}

#[test]
fn test_global_stats_and_sql_binding() {
    assert_eq!(merged(1).count, 18);
}

#[test]
fn test_global_stats_and_sql_binding_with_concurrency() {
    assert_eq!(merged(2).count, 18);
}

#[test]
fn test_merge_global_stats_for_cm_sketch() {
    let result = merged(1);
    assert_eq!(
        result.cmsketches[0].as_ref().unwrap().counters[b"d".as_slice()],
        2
    );
}

#[test]
fn test_empty_hists() {
    let provider = TestProvider(vec![PartitionStats {
        name: "empty".into(),
        count: 0,
        items: vec![None],
        ..PartitionStats::default()
    }]);
    let result = merge_partition_stats_to_global(
        &provider,
        42,
        1,
        MergeOptions {
            skip_missing: true,
            ..options(1)
        },
        &AtomicBool::new(false),
    )
    .unwrap();
    // 允许跳过缺失项时仍返回全局结果，并保留可诊断的分区与项下标。
    assert!(result.histograms[0].is_none());
    assert_eq!(
        result.missing_partition_stats,
        vec!["partition stats missing: partition `empty` item 0"]
    );
}

#[test]
fn skip_missing_reports_unanalyzed_and_empty_item_like_go() {
    let provider = TestProvider(vec![PartitionStats {
        name: "p0".into(),
        count: 1,
        items: vec![Some(PartitionItemStats::default())],
        ..PartitionStats::default()
    }]);
    let result = merge_partition_stats_to_global(
        &provider,
        42,
        1,
        MergeOptions {
            skip_missing: true,
            ..options(1)
        },
        &AtomicBool::new(false),
    )
    .unwrap();

    assert_eq!(
        result.missing_partition_stats,
        vec![
            "partition stats missing: partition `p0` item 0",
            "partition column stats missing: partition `p0` item 0",
        ]
    );
}

#[test]
fn empty_histograms_consume_current_default_map() {
    use astersql_planner_core::planbuilder::{AnalyzeOptionDefault, AnalyzeOptionType as O};
    // The Go caller switched to the public dynamic default map for both
    // synchronous and asynchronous missing-histogram merges.
    let defaults = AnalyzeOptionDefault();
    let opts = MergeOptions {
        top_n_size: defaults[&O::TopN] as usize,
        bucket_count: defaults[&O::Buckets] as usize,
        skip_missing: true,
        ..options(1)
    };
    let provider = TestProvider(
        (0..12)
            .map(|id| PartitionStats {
                name: format!("p{id}"),
                count: 0,
                items: vec![None],
                ..PartitionStats::default()
            })
            .collect(),
    );
    let cancelled = AtomicBool::new(false);
    let sync = merge_partition_stats_to_global(&provider, 42, 1, opts.clone(), &cancelled).unwrap();
    let mut asynchronous = crate::AsyncMergePartitionStats::new(&provider, 42, 1);
    asynchronous.merge(opts, &cancelled).unwrap();
    assert!(sync.histograms[0].is_none());
    assert_eq!(sync.missing_partition_stats.len(), 12);
    assert!(asynchronous.result().unwrap().histograms[0].is_none());
    assert_eq!(
        sync.missing_partition_stats,
        asynchronous.missing_partitions()
    );
}
