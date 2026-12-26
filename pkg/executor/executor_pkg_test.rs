// Copyright 2026 AsterSQL.
// Copyright 2016 PingCAP, Inc.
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

// executor 包级结果字段、Index Join 范围与慢查询统计的单元测试。
//
// 验证 `colNames2ResultFields`：库名回退、原始列/表名、以及别名长度截断
//（MySQL 兼容上限 256 字符）。

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::adapter::{FieldName, SchemaColumn, colNames2ResultFields};
use crate::builder::{IndexJoinLookUpContent, LogicalRange, buildRangesForIndexJoin};
use crate::distsql::{
    IndexLookUpExecutor, IndexLookUpRunTimeStats, IndexReaderExecutor, KeyRange,
    newIndexLookUpExecutorContext, newIndexReaderExecutorContext,
};
use crate::slow_query::slowQueryRuntimeStats;
use crate::table_readers_required_rows_test::RequiredRowsBackend;
use astersql_executor_internal_exec::adaptive_limit_controller::AdaptiveLimitConfig;
use astersql_util_memory::tracker::Tracker;

#[test]
fn TestDecodeOldRowValToChunkWithExtraCommitTS() {
    use crate::adapter::ExecExecutor;
    use crate::builder::BuildTypedPointGet;
    use crate::physical_plan_runtime_test::{MemoryRetriever, context};
    use astersql_meta_model::{ColumnInfo, NewExtraCommitTSColInfo, TableInfo};
    use astersql_parser_mysql::r#type::TypeLonglong;
    use astersql_planner_core_operator_physicalop::PointGetPlan;
    use astersql_types::datum::NewIntDatum;

    let column = ColumnInfo {
        ID: 1,
        FieldType: astersql_parser_types::NewFieldType(TypeLonglong),
        ..Default::default()
    };
    let table_id = 1;
    let handle = 1;
    let mut plan = PointGetPlan::New(context());
    plan.TblInfo = Some(TableInfo {
        ID: table_id,
        Columns: vec![column.clone()],
        ..Default::default()
    });
    plan.Columns = vec![column.clone(), NewExtraCommitTSColInfo()];
    plan.Handle = Some(handle);

    for empty_row in [false, true] {
        let (values, column_ids) = if empty_row {
            (Vec::new(), Vec::new())
        } else {
            (vec![NewIntDatum(42)], vec![column.ID])
        };
        let row =
            astersql_tablecodec::EncodeOldRow(None, values, column_ids, Vec::new(), None).unwrap();
        let key = astersql_tablecodec::EncodeRowKeyWithHandle(
            table_id,
            Box::new(astersql_kv::IntHandle(handle)),
        );
        let retriever = Arc::new(MemoryRetriever::default());
        retriever.Put(key, row);
        let mut point = BuildTypedPointGet(&plan, retriever, 1, 1).unwrap();
        point.Open().unwrap();
        let mut chunk = point.NewChunk();
        point
            .Next(&mut chunk)
            .unwrap_or_else(|err| panic!("empty_row={empty_row}: {err}"));
        assert_eq!(chunk.NumRows(), 1, "empty_row={empty_row}");
        let row = chunk.GetRow(0);
        assert_eq!(row.IsNull(0), empty_row);
        if !empty_row {
            assert_eq!(row.GetInt64(0), 42);
        }
        assert!(row.IsNull(1), "empty_row={empty_row}");
        point.Close().unwrap();
    }
}

struct NoDomainSession;

impl crate::builder::SessionContext for NoDomainSession {}

struct DomainSession(u64);

impl crate::builder::SessionContext for DomainSession {
    fn domain_server_id(&self) -> Option<u64> {
        Some(self.0)
    }
}

/// Corresponds to Go `TestGetMPPServerID`.
#[test]
fn TestGetMPPServerID() {
    astersql_domain_infosync::GlobalInfoSyncerInit(
        "mpp-server-id-test".into(),
        Arc::new(|| 7),
        None,
        None,
        None,
        astersql_domain_infosync::Codec::default(),
        false,
        None,
    )
    .expect("initialize process server info");

    assert_eq!(
        crate::mpp_gather::getMPPServerID(&NoDomainSession).unwrap(),
        7
    );
    assert_eq!(
        crate::mpp_gather::getMPPServerID(&DomainSession(11)).unwrap(),
        11
    );
}

/// 空 db_name 回退到会话库；过长 alias 截断到 256；表名用 original。
#[test]
fn executor_result_fields_apply_database_fallback_original_name_and_alias_limit() {
    let alias = "x".repeat(300);
    let fields = colNames2ResultFields(
        &[SchemaColumn {
            field_type: astersql_parser_types::NewFieldType(
                astersql_parser_mysql::r#type::TypeLonglong,
            ),
        }],
        &[FieldName {
            db_name: String::new(),
            table_name: "orders_alias".into(),
            original_table_name: "orders".into(),
            column_name: alias,
            original_column_name: "order_id".into(),
        }],
        "shop",
    );
    assert_eq!(fields[0].database_name, "shop");
    assert_eq!(fields[0].column_name, "order_id");
    assert_eq!(fields[0].column_alias.chars().count(), 256);
    assert_eq!(fields[0].table_name, "orders");
    assert_eq!(fields[0].table_alias, "orders_alias");
}

/// 对齐 Go `colNames2ResultFields` 的其余分支：无表名时不回退数据库，
/// 缺少原始列名时使用别名并设置 `EmptyOrgName`。
#[test]
fn executor_result_fields_preserve_empty_database_and_fall_back_to_alias_name() {
    let fields = colNames2ResultFields(
        &[SchemaColumn::default()],
        &[FieldName {
            column_name: "computed".into(),
            ..FieldName::default()
        }],
        "shop",
    );

    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].database_name, "");
    assert_eq!(fields[0].column_name, "computed");
    assert_eq!(fields[0].column_alias, "computed");
    assert!(fields[0].empty_original_name);
}

/// 对齐 Go `TestBuildKvRangesForIndexJoinWithoutCwc` 的核心范围展开契约。
#[test]
fn index_join_ranges_replace_each_join_key_offset_without_mutating_templates() {
    let templates = vec![
        LogicalRange {
            low: vec![1, 10, 2, 20, 3],
            high: vec![1, 10, 2, 20, 3],
        },
        LogicalRange {
            low: vec![4, 10, 5, 20, 6],
            high: vec![4, 10, 5, 20, 6],
        },
    ];
    let lookups = vec![
        IndexJoinLookUpContent {
            partition_id: 0,
            handle: Vec::new(),
            key_values: vec![7, 8],
        },
        IndexJoinLookUpContent {
            partition_id: 0,
            handle: Vec::new(),
            key_values: vec![9, 10],
        },
    ];

    let ranges =
        buildRangesForIndexJoin(&lookups, &templates, &[1, 3]).expect("expand index join ranges");

    assert_eq!(ranges.len(), 4);
    assert_eq!(ranges[0].low, vec![1, 7, 2, 8, 3]);
    assert_eq!(ranges[1].high, vec![4, 7, 5, 8, 6]);
    assert_eq!(ranges[2].low, vec![1, 9, 2, 10, 3]);
    assert_eq!(ranges[3].high, vec![4, 9, 5, 10, 6]);
    assert_eq!(templates[0].low, vec![1, 10, 2, 20, 3]);
}

#[test]
fn index_reader_partition_ranges_use_index_join_memory_tracker() {
    let backend = RequiredRowsBackend::new(Vec::new(), Duration::ZERO);
    let tracker = Arc::new(Tracker::new(1, -1));
    let mut reader = IndexReaderExecutor {
        scan: None,
        context: newIndexReaderExecutorContext(Arc::new(backend), 1, false),
        table_id: 101,
        index_id: 1,
        plans: Vec::new(),
        ranges: vec![KeyRange {
            start: vec![1],
            end: vec![2],
        }],
        access_conditions: Vec::new(),
        index_columns: Vec::new(),
        column_lengths: Vec::new(),
        table_ids: vec![101, 102],
        by_items: Vec::new(),
        descending: false,
        keep_order: false,
        dummy: true,
        result: None,
        merged_rows: VecDeque::new(),
        runtime_rows: 0,
        range_mem_tracker: Some(Arc::clone(&tracker)),
    };

    reader.Open().expect("build partition index ranges");
    assert!(tracker.BytesConsumed() > 0);
}

#[test]
fn index_lookup_partition_ranges_prefer_index_join_tracker_and_fall_back_to_executor_tracker() {
    let backend = RequiredRowsBackend::new(Vec::new(), Duration::ZERO);
    let index_join_tracker = Arc::new(Tracker::new(1, -1));
    let executor_tracker = Arc::new(Tracker::new(2, -1));
    let mut reader = IndexLookUpExecutor {
        context: newIndexLookUpExecutorContext(Arc::new(backend), 1, false),
        table_id: 101,
        index_id: 1,
        idx_plans: Vec::new(),
        tbl_plans: Vec::new(),
        ranges: vec![KeyRange {
            start: vec![1],
            end: vec![2],
        }],
        grouped_kv_ranges: Vec::new(),
        grouped_ranges: Vec::new(),
        partition_range_map: BTreeMap::from([(
            102,
            vec![KeyRange {
                start: vec![3],
                end: vec![4],
            }],
        )]),
        handle_offsets: Vec::new(),
        common_handle: false,
        partition_mode: true,
        keep_order: false,
        descending: false,
        pushed_limit: None,
        batch_size: 1,
        max_batch_size: 1,
        check_index_value: None,
        dummy: true,
        cancelled: Arc::default(),
        result_tx: None,
        result_rx: None,
        table_tx: None,
        index_join: None,
        table_joins: Vec::new(),
        pending: BTreeMap::new(),
        next_task_id: 0,
        current: VecDeque::new(),
        adaptive_current: VecDeque::new(),
        stats: Arc::new(Mutex::new(IndexLookUpRunTimeStats::default())),
        adaptive_limit_controller: None,
        report_adaptive_limit_stats: false,
        mem_tracker: Some(Arc::clone(&executor_tracker)),
        range_mem_tracker: Some(Arc::clone(&index_join_tracker)),
    };

    reader
        .buildTableKeyRanges()
        .expect("build index join ranges");
    assert!(index_join_tracker.BytesConsumed() > 0);
    assert_eq!(executor_tracker.BytesConsumed(), 0);

    reader.range_mem_tracker = None;
    reader
        .buildTableKeyRanges()
        .expect("build regular index lookup ranges");
    assert!(executor_tracker.BytesConsumed() > 0);
}

fn ordered_lookup_reader() -> IndexLookUpExecutor<RequiredRowsBackend> {
    let backend = RequiredRowsBackend::new(
        vec![
            vec![crate::distsql::Datum::Signed(1)],
            vec![crate::distsql::Datum::Signed(2)],
        ],
        Duration::ZERO,
    );
    IndexLookUpExecutor {
        context: newIndexLookUpExecutorContext(Arc::new(backend), 2, false),
        table_id: 101,
        index_id: 1,
        idx_plans: Vec::new(),
        tbl_plans: Vec::new(),
        ranges: vec![KeyRange {
            start: vec![1],
            end: vec![2],
        }],
        grouped_kv_ranges: Vec::new(),
        grouped_ranges: Vec::new(),
        partition_range_map: BTreeMap::new(),
        handle_offsets: vec![0],
        common_handle: false,
        partition_mode: false,
        keep_order: true,
        descending: false,
        pushed_limit: None,
        batch_size: 2,
        max_batch_size: 8,
        check_index_value: None,
        dummy: false,
        cancelled: Arc::default(),
        result_tx: None,
        result_rx: None,
        table_tx: None,
        index_join: None,
        table_joins: Vec::new(),
        pending: BTreeMap::new(),
        next_task_id: 0,
        current: VecDeque::new(),
        adaptive_current: VecDeque::new(),
        stats: Arc::new(Mutex::new(IndexLookUpRunTimeStats::default())),
        adaptive_limit_controller: None,
        report_adaptive_limit_stats: false,
        mem_tracker: None,
        range_mem_tracker: None,
    }
}

#[test]
fn ordered_index_lookup_reports_completed_tasks_to_adaptive_limit_controller() {
    let mut reader = ordered_lookup_reader();
    let config = AdaptiveLimitConfig {
        demand_rows: 2,
        initial_lookup_window: 2,
        max_lookup_window: 16,
        initial_lookup_batch_size: 2,
        max_lookup_batch_size: 8,
        ..Default::default()
    };
    for (paging, chunk, batch, window) in [(false, 32, 4, 4), (true, 2, 4, 4), (true, 32, 8, 16)] {
        let c = crate::builder::attach_adaptive_limit_lookup_controller(
            &mut reader,
            config,
            paging,
            chunk,
        );
        assert!(reader.report_adaptive_limit_stats);
        assert!(Arc::ptr_eq(
            reader.adaptive_limit_controller.as_ref().unwrap(),
            &c
        ));
        assert_eq!(c.ReserveLookup(8), (2, true));
        c.CompleteLookup(2, 2, 0);
        assert_eq!(c.Snapshot().lookup_batch_size, batch);
        assert_eq!(c.Snapshot().lookup_window, window);
    }
    let controller =
        crate::builder::attach_adaptive_limit_lookup_controller(&mut reader, config, true, 32);
    reader.Open().unwrap();
    assert_eq!(reader.Next(1).unwrap().len(), 1);
    assert_eq!(controller.Snapshot().lookup_reserved, 2);
    assert_eq!(reader.Next(1).unwrap().len(), 1);
    assert_eq!(controller.Snapshot().lookup_handles, 2);
    assert_eq!(controller.Snapshot().lookup_rows, 2);
    assert!(controller.Snapshot().stopped);
    reader.Close().unwrap();
    assert!(
        reader
            .stats
            .lock()
            .unwrap()
            .String()
            .contains("adaptive:{lookup:2/2")
    );
}

/// 完整保留 Go `TestSlowQueryRuntimeStats` 的 String/Clone/Merge 断言。
#[test]
fn slow_query_runtime_stats_match_go_format_clone_and_merge_contract() {
    let mut stats = slowQueryRuntimeStats {
        totalFileNum: 2,
        readFileNum: 2,
        readFile: Duration::from_secs(1),
        initialize: Duration::from_millis(1),
        readFileSize: 1024 * 1024 * 1024,
        parseLog: Duration::from_millis(100),
        concurrent: 15,
    };
    assert_eq!(
        stats.String(),
        "initialize: 1ms, read_file: 1s, parse_log: {time:100ms, concurrency:15}, total_file: 2, read_file: 2, read_size: 1024 MB"
    );
    assert_eq!(stats.Clone().String(), stats.String());

    stats.Merge(&stats.Clone());
    assert_eq!(
        stats.String(),
        "initialize: 2ms, read_file: 2s, parse_log: {time:200ms, concurrency:15}, total_file: 4, read_file: 4, read_size: 2 GB"
    );
}

#[test]
fn port_37a4cd4f43_complete_stats_string_merge_clone_reset() {
    use crate::mview_complete_delta_apply::{
        CompleteDeltaApplyRuntimeStats as S, RefreshWriterStats as W,
    };
    use astersql_util_execdetails::execdetails::{
        RuntimeStats, TpMViewCompleteDeltaApplyRuntimeStats,
    };
    let mut left = S {
        writer_time: Duration::from_millis(5),
        writer_detail: W {
            chunks: 1,
            row_ops: 4,
            insert_rows: 1,
            update_rows: 2,
            delete_rows: 1,
            ..Default::default()
        },
    };
    let right = S {
        writer_time: Duration::from_millis(7),
        writer_detail: W {
            chunks: 2,
            row_ops: 5,
            update_rows: 1,
            delete_rows: 1,
            ..Default::default()
        },
    };
    left.Merge(&right);
    assert_eq!(left.writer_time, Duration::from_millis(12));
    assert_eq!(
        left.writer_detail,
        W {
            chunks: 3,
            row_ops: 9,
            insert_rows: 1,
            update_rows: 3,
            delete_rows: 2,
            ..Default::default()
        }
    );
    assert_eq!(
        left.String(),
        "mview_complete_delta_apply:{writer:{time:12ms, chunks:3, row_ops:9, rows:{insert:1, update:3, delete:2}}}"
    );
    let cloned = left.CloneBox();
    assert_eq!(cloned.String(), left.String());
    assert_eq!(cloned.Tp(), TpMViewCompleteDeltaApplyRuntimeStats);
    left.Merge(&crate::mviewdeltamergeagg::MergeRuntimeStats::new(0));
    assert_eq!(cloned.String(), left.String());
    left.reset();
    assert_eq!(left.writer_detail, W::default());
    assert_eq!(left.writer_time, Duration::ZERO);
    assert!(cloned.String().contains("time:12ms"));
}

#[test]
fn port_37a4cd4f43_merge_stats_string_merge_clone_reset() {
    use crate::mview_complete_delta_apply::RefreshWriterStats as W;
    use crate::mviewdeltamergeagg::MergeRuntimeStats as S;
    use astersql_util_execdetails::execdetails::{RuntimeStats, TpMViewDeltaMergeAggRuntimeStats};
    let mut stats = S::new(2);
    stats.reader_time = Duration::from_secs(1);
    stats.writer_time = Duration::from_secs(2);
    stats.merge_worker_time[0] = Duration::from_secs(3);
    stats.writer_detail = W {
        chunks: 1,
        row_ops: 2,
        insert_rows: 1,
        noop_rows: 1,
        ..Default::default()
    };
    let clone = stats.CloneBox();
    assert_eq!(clone.String(), stats.String());
    assert_eq!(clone.Tp(), TpMViewDeltaMergeAggRuntimeStats);
    let mut other = S::new(2);
    other.reader_time = Duration::from_secs(1);
    other.merge_worker_time[1] = Duration::from_secs(4);
    other.writer_detail = W {
        chunks: 2,
        row_ops: 3,
        update_rows: 2,
        ..Default::default()
    };
    stats.Merge(&other);
    assert_eq!(stats.reader_time, Duration::from_secs(2));
    assert_eq!(stats.writer_detail.chunks, 3);
    assert_eq!(
        stats.String(),
        "mview_delta_merge_agg:{merge_worker:{total:2, active:2, min:3s, max:4s, avg:3.5s}, reader:2s, writer:{time:2s, chunks:3, row_ops:5, rows:{insert:1, update:2, delete:0, noop:1}}}"
    );
    stats.Merge(&S::new(4));
    assert_eq!(stats.merge_worker_time.len(), 4);
    assert!(clone.String().contains("active:1"));
    stats.Merge(&crate::mview_complete_delta_apply::CompleteDeltaApplyRuntimeStats::default());
    stats.reset(1);
    assert_eq!(stats.merge_worker_time, vec![Duration::ZERO]);
    assert_eq!(stats.writer_detail, W::default());
    stats.reset(-1);
    assert!(stats.merge_worker_time.is_empty());
    assert_eq!(
        S::new(-1).String(),
        "mview_delta_merge_agg:{merge_worker:{total:0, active:0}, reader:0s, writer:{time:0s, chunks:0, row_ops:0, rows:{insert:0, update:0, delete:0, noop:0}}}"
    );
}

#[test]
fn TestMergeRuntimeStats() {
    use crate::mview_complete_delta_apply::RefreshWriterStats;
    use crate::mviewdeltamergeagg::MergeRuntimeStats;
    use astersql_util_execdetails::execdetails::{RuntimeStats, TpMViewDeltaMergeAggRuntimeStats};

    let ms = Duration::from_millis;
    let mut stats = MergeRuntimeStats::new(3);
    stats.reader_time = ms(15);
    stats.writer_time = ms(8);
    stats.merge_worker_time = vec![ms(10), ms(20), Duration::ZERO];
    assert_eq!(
        stats.String(),
        "mview_delta_merge_agg:{merge_worker:{total:3, active:2, min:10ms, max:20ms, avg:15ms}, reader:15ms, writer:{time:8ms, chunks:0, row_ops:0, rows:{insert:0, update:0, delete:0, noop:0}}}"
    );

    let mut stats = MergeRuntimeStats {
        reader_time: ms(3),
        writer_time: ms(4),
        merge_worker_time: vec![ms(5), ms(7)],
        writer_detail: RefreshWriterStats {
            chunks: 1,
            row_ops: 11,
            noop_rows: 1,
            insert_rows: 3,
            update_rows: 5,
            delete_rows: 2,
            ..Default::default()
        },
    };
    let other = MergeRuntimeStats {
        reader_time: ms(2),
        writer_time: ms(1),
        merge_worker_time: vec![ms(1), ms(2), ms(9)],
        writer_detail: RefreshWriterStats {
            chunks: 2,
            row_ops: 9,
            noop_rows: 2,
            insert_rows: 1,
            update_rows: 4,
            delete_rows: 2,
            ..Default::default()
        },
    };
    stats.Merge(&other);
    assert_eq!(stats.reader_time, ms(5));
    assert_eq!(stats.writer_time, ms(5));
    assert_eq!(stats.merge_worker_time, [ms(6), ms(9), ms(9)]);
    assert_eq!(
        stats.writer_detail,
        RefreshWriterStats {
            chunks: 3,
            row_ops: 20,
            noop_rows: 3,
            insert_rows: 4,
            update_rows: 9,
            delete_rows: 4,
            ..Default::default()
        }
    );
    let cloned = stats.CloneBox();
    let cloned = cloned.as_any().downcast_ref::<MergeRuntimeStats>().unwrap();
    assert_eq!(cloned.reader_time, stats.reader_time);
    assert_eq!(cloned.writer_time, stats.writer_time);
    assert_eq!(cloned.merge_worker_time, stats.merge_worker_time);
    assert_eq!(cloned.writer_detail, stats.writer_detail);
    assert_eq!(cloned.String(), stats.String());
    assert_eq!(cloned.Tp(), TpMViewDeltaMergeAggRuntimeStats);
}

#[test]
fn TestAdaptiveLimitEligibility() {
    use crate::builder::{
        AdaptiveReaderProperties, adaptive_limit_index_lookup_candidate,
        adaptive_limit_single_read_eligible,
    };
    use astersql_planner_core_base::PhysicalPlan;
    use astersql_planner_core_operator_physicalop as op;
    let ctx = crate::physical_plan_runtime_test::context();
    let mut reader = ordered_lookup_reader();
    let mut lookup = op::PhysicalIndexLookUpReader::New(ctx.clone());
    lookup.KeepOrder = true;
    let mut projection = op::PhysicalProjection::New(ctx.clone());
    let eligible = |p: &dyn PhysicalPlan, r: &mut IndexLookUpExecutor<RequiredRowsBackend>| {
        adaptive_limit_index_lookup_candidate(p, r, Default::default(), Default::default())
            .is_some()
    };
    assert!(!eligible(&projection, &mut reader));
    assert!(eligible(&lookup, &mut reader));
    projection.set_children(vec![Box::new(lookup)]);
    assert!(eligible(&projection, &mut reader));
    reader.pushed_limit = Some(crate::distsql::Limit {
        offset: 0,
        count: 10,
    });
    assert!(!eligible(&projection, &mut reader));
    reader.pushed_limit = None;
    reader.partition_mode = true;
    assert!(!eligible(&projection, &mut reader));
    reader.partition_mode = false;
    reader.context.dist_sql_concurrency = 1;
    assert!(!eligible(&projection, &mut reader));
    reader.context.dist_sql_concurrency = 2;
    reader.keep_order = false;
    assert!(!eligible(&projection, &mut reader));
    reader.keep_order = true;
    crate::builder::attach_adaptive_limit_lookup_controller(
        &mut reader,
        Default::default(),
        false,
        32,
    );
    assert!(!eligible(&projection, &mut reader));
    reader.adaptive_limit_controller = None;
    let mut selection = op::PhysicalSelection::New(ctx.clone());
    selection.set_children(vec![Box::new(projection)]);
    assert!(!eligible(&selection, &mut reader));

    let mut table = op::PhysicalTableReader::New(ctx.clone());
    let mut scan = op::PhysicalTableScan::New(ctx.clone());
    scan.KeepOrder = true;
    scan.Table = Some(Default::default());
    table.TablePlan = Some(Box::new(scan));
    assert!(adaptive_limit_single_read_eligible(
        &table,
        Default::default()
    ));
    for props in [
        AdaptiveReaderProperties {
            dummy: true,
            ..Default::default()
        },
        AdaptiveReaderProperties {
            grouped_ranges: true,
            ..Default::default()
        },
        AdaptiveReaderProperties {
            group_by_columns: true,
            ..Default::default()
        },
        AdaptiveReaderProperties {
            by_items: true,
            ..Default::default()
        },
        AdaptiveReaderProperties {
            partition_ranges: true,
            ..Default::default()
        },
        AdaptiveReaderProperties {
            custom_range_builder: true,
            ..Default::default()
        },
    ] {
        assert!(!adaptive_limit_single_read_eligible(&table, props));
    }
    table.StoreType = astersql_kv::StoreType::TiFlash;
    assert!(!adaptive_limit_single_read_eligible(
        &table,
        Default::default()
    ));
    table.StoreType = astersql_kv::StoreType::TiKV;
    let mut scan = op::PhysicalTableScan::New(ctx.clone());
    scan.KeepOrder = true;
    scan.Table = Some(astersql_meta_model::TableInfo {
        PKIsHandle: true,
        ..Default::default()
    });
    table.TablePlan = Some(Box::new(scan));
    assert!(!adaptive_limit_single_read_eligible(
        &table,
        Default::default()
    ));
    for unsigned in [true, false] {
        use astersql_parser_mysql::r#type::{PriKeyFlag, UnsignedFlag};
        let mut pk = astersql_meta_model::ColumnInfo::default();
        pk.SetFlag(PriKeyFlag | if unsigned { UnsignedFlag } else { 0 });
        let mut scan = op::PhysicalTableScan::New(ctx.clone());
        scan.KeepOrder = true;
        scan.Table = Some(astersql_meta_model::TableInfo {
            PKIsHandle: true,
            Columns: vec![pk],
            ..Default::default()
        });
        table.TablePlan = Some(Box::new(scan));
        assert_eq!(
            adaptive_limit_single_read_eligible(&table, Default::default()),
            !unsigned
        );
    }
    let mut index = op::PhysicalIndexReader::New(ctx.clone());
    assert!(!adaptive_limit_single_read_eligible(
        &index,
        Default::default()
    ));
    let mut scan = op::PhysicalIndexScan::New(ctx);
    scan.Table = Some(Default::default());
    scan.KeepOrder = true;
    index.IndexPlan = Some(Box::new(scan));
    assert!(adaptive_limit_single_read_eligible(
        &index,
        Default::default()
    ));
    assert!(!adaptive_limit_single_read_eligible(
        &index,
        AdaptiveReaderProperties {
            group_by_columns: true,
            ..Default::default()
        }
    ));
}
