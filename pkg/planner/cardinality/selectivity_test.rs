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

// 选择率相关辅助逻辑的单元测试。
//
// 覆盖 StatsNode 类型排序、索引前缀查找、贪心覆盖、常量列识别、
// out-of-range 启发式、MV Index 路径选择率以及最后桶末值判定。

use crate::*;

/// 轻量 CardinalityContext：只提供 SessionVars，表达式/Range 路径会 panic。
struct TestContext {
    vars: variable::SessionVars,
}

impl Default for TestContext {
    fn default() -> Self {
        Self {
            vars: variable::SessionVars::default(),
        }
    }
}

impl CardinalityContext for TestContext {
    fn GetSessionVars(&self) -> &variable::SessionVars {
        &self.vars
    }

    fn GetExprCtx(&self) -> &dyn planctx_dependency::exprctx::ExprContext {
        panic!("this estimator test does not evaluate expressions")
    }

    fn GetRangerCtx(&self) -> &planctx_dependency::rangerctx::RangerContext<'_> {
        panic!("this estimator test does not build ranges")
    }
}

/// 构造用于贪心算法测试的 StatsNode。
fn stats_node(
    id: i64,
    node_type: i32,
    mask: i64,
    selectivity: f64,
    num_columns: usize,
) -> StatsNode {
    StatsNode {
        ID: id,
        Tp: node_type,
        mask,
        Selectivity: selectivity,
        numCols: num_columns,
        ..Default::default()
    }
}

/// 包装 StatsNode 为贪心候选，并设置当前覆盖位数。
fn choice(node: StatsNode, cover_count: i32) -> statsNodeForGreedyChoice {
    statsNodeForGreedyChoice {
        StatsNode: node,
        idx: 0,
        coverCount: cover_count,
    }
}

/// 浮点近似相等断言，容忍 1e-12 绝对误差。
fn assert_close(expected: f64, actual: f64) {
    assert!(
        (expected - actual).abs() <= 1e-12,
        "expected {expected}, got {actual}"
    );
}

/// 构造整型列表达式盒，列 ID 与 UniqueID 相同。
fn column_expression(id: i64) -> expression::ExprBox {
    Box::new(expression::Column::new(
        *types::NewFieldType(mysql::TypeLonglong),
        id,
        id,
        0,
    ))
}

/// 构造整型列元数据，可分别指定 schema ID 与 UniqueID。
fn column(id: i64, unique_id: i64) -> expression::Column {
    expression::Column::new(*types::NewFieldType(mysql::TypeLonglong), id, unique_id, 0)
}

/// 构造 int64 常量表达式盒。
fn constant_expression(value: i64) -> expression::ExprBox {
    Box::new(expression::NewInt64Const(value))
}

#[test]
/// 核对 compareType 与 Go 对列/索引/主键的相对排序一致。
fn test_compare_type_preserves_go_ordering() {
    crate::main_test::setup_for_cardinality_test();

    assert_eq!(0, compareType(IndexType, IndexType));
    assert_eq!(0, compareType(PkType, PkType));
    assert_eq!(0, compareType(ColType, ColType));
    assert_eq!(-1, compareType(ColType, IndexType));
    assert_eq!(-1, compareType(ColType, PkType));
    assert_eq!(1, compareType(IndexType, ColType));
    assert_eq!(1, compareType(PkType, ColType));
    assert_eq!(-1, compareType(IndexType, PkType));
    assert_eq!(1, compareType(PkType, IndexType));
}

#[test]
/// 核对索引列 UniqueID 前缀查找：完整前缀、遇缺口截断、首列缺失。
fn test_find_prefix_of_index() {
    crate::main_test::setup_for_cardinality_test();

    let columns = vec![column(20, 2), column(10, 1), column(40, 4)];

    let prefix = findPrefixOfIndex(&columns, &[1, 2, 4]);
    assert_eq!(
        vec![1, 2, 4],
        prefix.iter().map(|c| c.UniqueID).collect::<Vec<_>>()
    );

    let stopped_at_gap = findPrefixOfIndex(&columns, &[1, 3, 4]);
    assert_eq!(
        vec![1],
        stopped_at_gap
            .iter()
            .map(|c| c.UniqueID)
            .collect::<Vec<_>>()
    );

    assert!(findPrefixOfIndex(&columns, &[3, 1]).is_empty());
    assert!(findPrefixOfIndex(&columns, &[]).is_empty());
}

#[test]
/// 贪心覆盖应稳定选出覆盖最多且排序优先的集合（与 Go 用例对齐）。
fn test_selectivity_greedy_algo_matches_go_case() {
    crate::main_test::setup_for_cardinality_test();

    let mut nodes = vec![
        stats_node(1, ColType, 0b0011, 0.0, 2),
        stats_node(2, ColType, 0b0101, 0.0, 2),
        stats_node(3, ColType, 0b1001, 0.0, 2),
    ];
    let used_sets = GetUsableSetsByGreedy(&mut nodes);
    assert_eq!(1, used_sets.len());
    assert_eq!(1, used_sets[0].ID);

    nodes.swap(0, 1);
    let used_sets = GetUsableSetsByGreedy(&mut nodes);
    assert_eq!(1, used_sets.len());
    assert_eq!(
        1, used_sets[0].ID,
        "selection must be stable across input order"
    );
}

#[test]
/// 互不重叠的 mask 应全部被选中，且最终 mask 无交集。
fn test_selectivity_greedy_uses_all_disjoint_sets() {
    crate::main_test::setup_for_cardinality_test();

    let mut nodes = vec![
        stats_node(10, IndexType, 0b0011, 0.05, 2),
        stats_node(11, IndexType, 0b1100, 0.10, 2),
        stats_node(12, IndexType, 0b0001, 0.01, 1),
    ];
    let used_sets = GetUsableSetsByGreedy(&mut nodes);
    assert_eq!(
        vec![10, 11],
        used_sets.iter().map(|node| node.ID).collect::<Vec<_>>()
    );
    assert_eq!(0, used_sets[0].mask & used_sets[1].mask);
}

#[test]
/// 逐条验证 isBetterThan 的六级优先级链。
fn test_greedy_choice_priority_chain() {
    crate::main_test::setup_for_cardinality_test();

    let column = choice(stats_node(1, ColType, 1, 0.01, 1), 1);
    let index = choice(stats_node(2, IndexType, 1, 0.90, 8), 1);
    assert!(index.isBetterThan(&column));

    let one_bit = choice(stats_node(3, IndexType, 1, 0.01, 1), 1);
    let two_bits = choice(stats_node(4, IndexType, 3, 0.90, 8), 2);
    assert!(two_bits.isBetterThan(&one_bit));

    let mut partial = stats_node(5, IndexType, 3, 0.01, 1);
    partial.partCover = true;
    let complete = stats_node(6, IndexType, 3, 0.90, 8);
    assert!(choice(complete, 2).isBetterThan(&choice(partial, 2)));

    let mut fewer_access = stats_node(7, IndexType, 3, 0.01, 1);
    fewer_access.minAccessCondsForDNFCond = 1;
    let mut more_access = stats_node(8, IndexType, 3, 0.90, 8);
    more_access.minAccessCondsForDNFCond = 2;
    assert!(choice(more_access, 2).isBetterThan(&choice(fewer_access, 2)));

    let narrow = stats_node(9, IndexType, 3, 0.90, 1);
    let wide = stats_node(10, IndexType, 3, 0.01, 2);
    assert!(choice(narrow, 2).isBetterThan(&choice(wide, 2)));

    let selective = stats_node(11, IndexType, 3, 0.01, 2);
    let unselective = stats_node(12, IndexType, 3, 0.10, 2);
    assert!(choice(selective, 2).isBetterThan(&choice(unselective, 2)));
}

#[test]
/// 两侧分别为列与常量时应返回列 ID，其它形态返回 unknownColumnID。
fn test_get_constant_column_id() {
    crate::main_test::setup_for_cardinality_test();

    assert_eq!(
        7,
        getConstantColumnID(&[column_expression(7), constant_expression(1)])
    );
    assert_eq!(
        9,
        getConstantColumnID(&[constant_expression(1), column_expression(9)])
    );
    assert_eq!(
        unknownColumnID,
        getConstantColumnID(&[column_expression(1)])
    );
    assert_eq!(
        unknownColumnID,
        getConstantColumnID(&[constant_expression(1), constant_expression(2)])
    );
    assert_eq!(
        unknownColumnID,
        getConstantColumnID(&[column_expression(1), column_expression(2)])
    );
}

#[test]
/// out-of-range 等值选择率：无增量行、NDV 下限与增量裁剪。
fn test_out_of_range_equal_selectivity() {
    crate::main_test::setup_for_cardinality_test();
    let context = TestContext::default();

    assert_close(0.0, outOfRangeEQSelectivity(&context, 100, 1_000, 1_000));
    assert_close(0.01, outOfRangeEQSelectivity(&context, 10, 1_100, 1_000));
    assert_close(
        0.001,
        outOfRangeEQSelectivity(&context, 1_000, 1_100, 1_000),
    );
    assert_close(0.001, outOfRangeEQSelectivity(&context, 100, 1_001, 1_000));
}

#[test]
/// TopN 覆盖全部 NDV 时未命中行数估算的边界分支。
fn test_out_of_range_full_ndv() {
    crate::main_test::setup_for_cardinality_test();

    assert_close(0.0, outOfRangeFullNDV(10.0, 100.0, 100.0, 200.0, 1.0, 0));
    assert_close(1.0, outOfRangeFullNDV(10.0, 100.0, 100.0, 150.0, 1.0, 50));
    assert_close(
        9.0,
        outOfRangeFullNDV(100.0, 100.0, 100.0, 1_000.0, 1.0, 900),
    );
    assert_close(
        6.0,
        outOfRangeFullNDV(100.0, 1_000.0, 800.0, 600.0, 1.0, 400),
    );
    assert_close(1.0, outOfRangeFullNDV(10.0, 100.0, 100.0, 200.0, 2.0, 100));
    assert_close(1.0, outOfRangeFullNDV(0.0, 100.0, 0.0, 200.0, 1.0, 100));
}

#[test]
/// MV Index partial path：intersection 乘法与 union 容斥公式。
fn test_mv_index_path_selectivity_intersection_and_union() {
    crate::main_test::setup_for_cardinality_test();

    let coll = statistics::NewHistColl(1, 100, 0, 0, 0);
    let first = planutil::AccessPath {
        IsIntHandlePath: true,
        CountAfterAccess: 25.0,
        ..Default::default()
    };
    let second = planutil::AccessPath {
        IsCommonHandlePath: true,
        CountAfterAccess: 50.0,
        ..Default::default()
    };

    assert_close(
        0.125,
        CalcTotalSelectivityForMVIdxPath(&coll, &[&first, &second], true),
    );
    assert_close(
        0.625,
        CalcTotalSelectivityForMVIdxPath(&coll, &[&first, &second], false),
    );
}

#[test]
/// CountAfterAccess 越界时应夹紧到 [0,1]，空路径有确定默认值。
fn test_mv_index_path_selectivity_clamps_counts() {
    crate::main_test::setup_for_cardinality_test();

    let coll = statistics::NewHistColl(1, 100, 0, 0, 0);
    let above_total = planutil::AccessPath {
        IsIntHandlePath: true,
        CountAfterAccess: 120.0,
        ..Default::default()
    };
    let below_zero = planutil::AccessPath {
        IsIntHandlePath: true,
        CountAfterAccess: -10.0,
        ..Default::default()
    };

    assert_close(
        0.0,
        CalcTotalSelectivityForMVIdxPath(&coll, &[&above_total, &below_zero], true),
    );
    assert_close(
        1.0,
        CalcTotalSelectivityForMVIdxPath(&coll, &[&above_total, &below_zero], false),
    );
    assert_close(1.0, CalcTotalSelectivityForMVIdxPath(&coll, &[], true));
    assert_close(0.0, CalcTotalSelectivityForMVIdxPath(&coll, &[], false));
}

#[test]
/// 最后桶末值低估启发式：仅在新增行足够且 Repeat 过小时触发。
fn test_last_bucket_end_value_heuristic() {
    crate::main_test::setup_for_cardinality_test();
    let context = TestContext::default();
    let field_type = types::NewFieldType(mysql::TypeLonglong);
    let mut histogram = statistics::NewHistogram(1, 11, 0, 0, &field_type, 2, 0);
    histogram.AppendBucketWithNDV(
        &types::NewIntDatum(1),
        &types::NewIntDatum(10),
        1_000,
        100,
        10,
    );
    histogram.AppendBucketWithNDV(
        &types::NewIntDatum(11),
        &types::NewIntDatum(11),
        1_001,
        1,
        1,
    );

    assert!(IsLastBucketEndValueUnderrepresented(
        &context,
        &histogram,
        types::NewIntDatum(11),
        1.0,
        11.0,
        1_101,
        100,
    ));
    assert!(!IsLastBucketEndValueUnderrepresented(
        &context,
        &histogram,
        types::NewIntDatum(11),
        1.0,
        11.0,
        1_101,
        0,
    ));
    assert!(!IsLastBucketEndValueUnderrepresented(
        &context,
        &histogram,
        types::NewIntDatum(10),
        1.0,
        11.0,
        1_101,
        100,
    ));
    assert!(!IsLastBucketEndValueUnderrepresented(
        &context,
        &histogram,
        types::NewIntDatum(11),
        50.0,
        11.0,
        1_101,
        100,
    ));
    assert!(!IsLastBucketEndValueUnderrepresented(
        &context,
        &histogram,
        types::NewIntDatum(11),
        1.0,
        11.0,
        1_010,
        10,
    ));
}

#[test]
/// 默认 StatsNode 不应声称已覆盖任何谓词位。
fn test_stats_node_default_does_not_claim_predicate_coverage() {
    crate::main_test::setup_for_cardinality_test();

    let node = StatsNode::default();
    assert_eq!(0, node.mask);
    assert_eq!(0, node.numCols);
    assert!(!node.partCover);
    assert!(node.Ranges.is_empty());
}

#[test]
/// 伪统计唯一键判断必须保留 Go 的 UniqueKeyFlag 语义，而不只识别主键。
fn test_pseudo_unique_key_uses_unique_key_flag() {
    crate::main_test::setup_for_cardinality_test();

    let mut field_type = *types::NewFieldType(mysql::TypeLonglong);
    field_type.AddFlag(mysql::UniqueKeyFlag);
    let unique_info = statistics::ColumnInfo {
        ID: 1,
        Name: "unique_col".to_owned(),
        FieldType: field_type,
        IsPrimaryKey: false,
    };
    assert!(crate::pseudo::pseudoColumnHasUniqueKey(&unique_info));

    let primary_info = statistics::ColumnInfo {
        IsPrimaryKey: true,
        ..unique_info.clone()
    };
    assert!(crate::pseudo::pseudoColumnHasUniqueKey(&primary_info));

    let ordinary_info = statistics::ColumnInfo {
        FieldType: *types::NewFieldType(mysql::TypeLonglong),
        IsPrimaryKey: false,
        ..unique_info
    };
    assert!(!crate::pseudo::pseudoColumnHasUniqueKey(&ordinary_info));
}

#[test]
/// 统计过滤估算应把实际表达式树中的列索引归一化为单列 chunk 的索引 0。
fn test_prepare_filter_for_stats_evaluation_updates_expression_column() {
    crate::main_test::setup_for_cardinality_test();

    let mut col = column(1, 1);
    col.Index = 7;
    let mut filter: expression::ExprBox = Box::new(col);
    crate::selectivity::prepareFilterForStatsEvaluation(filter.as_mut());
    assert_eq!(0, filter.as_column().unwrap().Index);
}

struct RangeTestContext {
    vars: variable::SessionVars,
    expr: std::sync::Arc<exprstatic::ExprContext>,
    ranger: planctx_dependency::rangerctx::RangerContext<'static>,
}

impl Default for RangeTestContext {
    fn default() -> Self {
        let expr = std::sync::Arc::new(exprstatic::NewExprContext(Vec::new()));
        Self {
            vars: variable::SessionVars::default(),
            ranger: planctx_dependency::rangerctx::RangerContext {
                TypeCtx: (*expression::types::DefaultStmtNoWarningContext).clone(),
                ErrCtx: ranger::errctx::StrictNoWarningContext.clone(),
                ExprCtx: expr.clone(),
                RangeFallbackHandler: None,
                PlanCacheTracker: None,
                OptimizerFixControl: std::collections::HashMap::new(),
                UseCache: false,
                RegardNULLAsPoint: false,
                OptPrefixIndexSingleScan: false,
            },
            expr,
        }
    }
}

impl CardinalityContext for RangeTestContext {
    fn GetSessionVars(&self) -> &variable::SessionVars {
        &self.vars
    }

    fn GetExprCtx(&self) -> &dyn planctx_dependency::exprctx::ExprContext {
        self.expr.as_ref()
    }

    fn GetRangerCtx(&self) -> &planctx_dependency::rangerctx::RangerContext<'_> {
        &self.ranger
    }
}

#[test]
fn selectivity_builds_ranges_for_each_appended_common_handle_column() {
    crate::main_test::setup_for_cardinality_test();
    let context = RangeTestContext::default();
    for handle_columns in [2, 3] {
        let ft = types::NewFieldType(mysql::TypeBlob);
        let encode = |value| {
            codec::EncodeKey(chrono_tz::UTC, Vec::new(), vec![types::NewIntDatum(value)]).unwrap()
        };
        let mut histogram = statistics::NewHistogram(1, 10, 0, 0, &ft, 1, 0);
        histogram.AppendBucket(
            &types::NewBytesDatum(encode(0)),
            &types::NewBytesDatum(encode(9)),
            100,
            10,
        );
        let mut coll = statistics::NewHistColl(1, 100, 0, 0, 1);
        coll.SetIdx(
            1,
            Box::new(statistics::Index {
                CMSketch: None,
                TopN: None,
                FMSketch: None,
                Info: Some(statistics::IndexInfo {
                    ID: 1,
                    Columns: vec![statistics::IndexColumnInfo {
                        Length: types::UnspecifiedLength,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                Histogram: histogram,
                StatsLoadedStatus: statistics::NewStatsFullLoadStatus(),
                PhysicalID: 1,
                StatsVer: statistics::Version2 as i64,
            }),
        );
        coll.Idx2ColUniqueIDs
            .insert(1, (1..=handle_columns + 1).collect());
        let filters = (1..=handle_columns + 1)
            .map(|id| {
                expression::NewFunction(
                    context.expr.as_ref(),
                    ast::EQ,
                    *types::NewFieldType(mysql::TypeTiny),
                    vec![column_expression(id), constant_expression(5)],
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        // No filled access path: Selectivity must build the extended index ranges
        // itself, including every appended dimension, through the real ranger.
        let columns = (1..=handle_columns + 1)
            .map(|id| column(id, id))
            .collect::<Vec<_>>();
        let (mask, ranges, partial, _, _) = getMaskAndRanges(
            &context,
            &filters,
            ranger::IndexRangeType,
            &vec![types::UnspecifiedLength; columns.len()],
            None,
            &columns,
        )
        .unwrap();
        assert_eq!(mask, (1 << filters.len()) - 1);
        assert!(!partial);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].LowVal.len(), columns.len());
        let column_refs = columns.iter().collect::<Vec<_>>();
        let range_refs = ranges.iter().collect::<Vec<_>>();
        let expected = GetRowCountByIndexRanges(&context, &coll, 1, &range_refs, &column_refs)
            .unwrap()
            .Est
            / 100.0;
        assert_close(
            expected.max(0.01),
            Selectivity(&context, &coll, &filters, &[]).unwrap(),
        );
    }
}

#[test]
fn test_get_mask_and_selectivity_formv_index_commit_50f33bc() {
    use crate::selectivity::estimate_mv_index_selectivity;

    crate::main_test::setup_for_cardinality_test();
    let context = RangeTestContext::default();
    let mut coll = statistics::NewHistColl(1, 100, 0, 0, 1);
    let mut index = statistics::Index {
        CMSketch: None,
        TopN: None,
        FMSketch: None,
        Info: Some(statistics::IndexInfo {
            ID: 1,
            MVIndex: true,
            Columns: ["array_value", "id"]
                .into_iter()
                .map(|name| statistics::IndexColumnInfo {
                    Name: name.into(),
                    Length: types::UnspecifiedLength,
                })
                .collect(),
            ..Default::default()
        }),
        Histogram: statistics::NewHistogram(
            1,
            0,
            0,
            0,
            &types::NewFieldType(mysql::TypeBlob),
            0,
            0,
        ),
        StatsLoadedStatus: statistics::NewStatsFullLoadStatus(),
        PhysicalID: 1,
        StatsVer: statistics::Version2 as i64,
    };
    coll.MVIdx2Columns.insert(1, vec![2, 1]);
    let compare = |operator: &str, id: i64, value: i64| {
        expression::NewFunction(
            context.expr.as_ref(),
            operator,
            *types::NewFieldType(mysql::TypeTiny),
            vec![column_expression(id), constant_expression(value)],
        )
        .unwrap()
    };
    // The array member is represented by its equality after array expansion.
    let filters = [
        compare(ast::GE, 1, 100),
        compare(ast::EQ, 2, 1),
        compare(ast::LT, 1, 200),
    ];
    for (length, expected_mask) in [(types::UnspecifiedLength, 0b111), (10, 0b010)] {
        index.Info.as_mut().unwrap().Columns[1].Length = length;
        coll.SetIdx(1, Box::new(index.clone()));
        let (selectivity, mask, ok) = estimate_mv_index_selectivity(
            &context,
            &coll,
            1,
            &filters,
            |_, filters, columns, index| {
                assert_eq!(
                    columns
                        .iter()
                        .map(|column| column.UniqueID)
                        .collect::<Vec<_>>(),
                    [2, 1]
                );
                assert_eq!(index.Columns[0].Name.L, "array_value");
                assert_eq!(index.Columns[1].Name.L, "id");
                if index.Columns[1].Length == types::UnspecifiedLength as isize {
                    (filters.to_vec(), Vec::new(), 4)
                } else {
                    (
                        vec![filters[1].CloneExpr()],
                        vec![filters[0].CloneExpr(), filters[2].CloneExpr()],
                        4,
                    )
                }
            },
            |context, access, columns, index, coll| {
                assert_eq!(
                    index.Columns[1].Length,
                    coll.GetIdx(1).unwrap().InfoRef().Columns[1].Length as isize
                );
                let lengths = [types::UnspecifiedLength, types::UnspecifiedLength];
                let (_, ranges, _, _, _) = getMaskAndRanges(
                    context,
                    access,
                    ranger::IndexRangeType,
                    &lengths,
                    None,
                    columns,
                )
                .unwrap();
                assert_eq!(ranges.len(), 1);
                assert_eq!(
                    ranges[0].LowVal.len(),
                    if access.len() == 3 { 2 } else { 1 }
                );
                if access.len() == 3 {
                    assert_eq!(ranges[0].LowVal[1].GetInt64(), 100);
                    assert_eq!(ranges[0].HighVal[1].GetInt64(), 200);
                    assert!(!ranges[0].LowExclude);
                    assert!(ranges[0].HighExclude);
                }
                let path = Box::leak(Box::new(planutil::AccessPath {
                    CountAfterAccess: 25.0,
                    ..Default::default()
                }));
                BuildPartialPaths4MVIndexResult {
                    partialPaths: vec![path],
                    isIntersection: false,
                    ok: true,
                    err: None,
                }
            },
        );
        assert!(ok);
        assert_eq!(mask, expected_mask);
        assert_close(0.25, selectivity);
    }
}

#[test]
fn prefixed_common_handle_estimation_uses_full_values_and_cached_scan_ranges() {
    crate::main_test::setup_for_cardinality_test();
    let context = RangeTestContext::default();
    let integer = *types::NewFieldType(mysql::TypeLonglong);
    let mut varchar = *types::NewFieldType(mysql::TypeVarchar);
    varchar.SetFlen(64);
    let columns = vec![
        expression::Column::new(integer.clone(), 1, 1, 0),
        expression::Column::new(varchar.clone(), 2, 2, 1),
        expression::Column::new(integer.clone(), 3, 3, 2),
    ];
    let encode = |datum| codec::EncodeKey(chrono_tz::UTC, Vec::new(), vec![datum]).unwrap();
    let mut index_top = statistics::NewTopN(10);
    for value in 0..10 {
        index_top.AppendTopN(encode(types::NewIntDatum(value)), 10);
    }
    index_top.Sort();
    let mut coll = statistics::NewHistColl(1, 100, 0, 3, 1);
    coll.StatsVer = statistics::Version2;
    coll.SetIdx(
        1,
        Box::new(statistics::Index {
            CMSketch: None,
            TopN: Some(index_top.clone()),
            FMSketch: None,
            Info: Some(statistics::IndexInfo {
                ID: 1,
                Columns: vec![statistics::IndexColumnInfo {
                    Length: types::UnspecifiedLength,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            Histogram: statistics::NewHistogram(
                1,
                10,
                0,
                0,
                &types::NewFieldType(mysql::TypeBlob),
                0,
                0,
            ),
            StatsLoadedStatus: statistics::NewStatsFullLoadStatus(),
            PhysicalID: 1,
            StatsVer: statistics::Version2 as i64,
        }),
    );
    coll.Idx2ColUniqueIDs.insert(1, vec![1, 2, 3]);
    for (id, field) in [(1, integer.clone()), (2, varchar), (3, integer)] {
        let mut top = statistics::NewTopN(100);
        if id == 1 {
            top = index_top.clone();
        } else {
            for value in 1..=100 {
                let datum = if id == 2 {
                    types_dependency::datum::NewStringDatum(format!("pp_{value:03}"))
                } else {
                    types::NewIntDatum(value)
                };
                top.AppendTopN(encode(datum), 1);
            }
            top.Sort();
        }
        coll.SetCol(
            id,
            Box::new(statistics::Column {
                CMSketch: None,
                TopN: Some(top),
                FMSketch: None,
                Info: None,
                Histogram: statistics::NewHistogram(
                    id,
                    if id == 1 { 10 } else { 100 },
                    0,
                    0,
                    &field,
                    0,
                    0,
                ),
                StatsLoadedStatus: statistics::NewStatsFullLoadStatus(),
                PhysicalID: 1,
                StatsVer: statistics::Version2 as i64,
                IsHandle: false,
            }),
        );
    }
    let values = [
        types::NewIntDatum(5),
        types_dependency::datum::NewStringDatum("pp_055".to_owned()),
        types::NewIntDatum(55),
    ];
    let compare = |offset: usize, name: &str| {
        expression::NewFunction(
            context.expr.as_ref(),
            name,
            *types::NewFieldType(mysql::TypeTiny),
            vec![
                Box::new(columns[offset].clone()),
                Box::new({
                    let mut value = expression::NewInt64Const(0);
                    value.Value = values[offset].clone();
                    value.RetType = columns[offset].RetType.clone();
                    value
                }),
            ],
        )
        .unwrap()
    };
    let branches = (0..3)
        .map(|offset| {
            let mut terms = (0..offset).map(|i| compare(i, ast::EQ)).collect::<Vec<_>>();
            terms.push(compare(offset, ast::GT));
            expression::ComposeCNFCondition(context.expr.as_ref(), &terms).unwrap()
        })
        .collect::<Vec<_>>();
    let filters = vec![expression::ComposeDNFCondition(context.expr.as_ref(), &branches).unwrap()];
    let (mask, ranges, partial, _, _) = getMaskAndRanges(
        &context,
        &filters,
        ranger::IndexRangeType,
        &[-1, -1, -1],
        None,
        &columns,
    )
    .unwrap();
    assert_eq!(mask, 1);
    assert!(!partial);
    assert!(
        ranges
            .iter()
            .any(|range| range.LowVal.len() == 3 && range.LowVal[1].GetString() == "pp_055")
    );
    let estimate = Selectivity(&context, &coll, &filters, &[]).unwrap();
    let column_refs = columns.iter().collect::<Vec<_>>();
    let range_refs = ranges.iter().collect::<Vec<_>>();
    let full_count = GetRowCountByIndexRanges(&context, &coll, 1, &range_refs, &column_refs)
        .unwrap()
        .Est;
    assert_close(full_count / 100.0, estimate);
    let (mask, ranges, partial, min_access, _) = getMaskAndRanges(
        &context,
        &filters,
        ranger::IndexRangeType,
        &[-1, 2, -1],
        None,
        &columns,
    )
    .unwrap();
    assert_eq!(mask, 1);
    assert!(partial);
    assert!(
        ranges
            .iter()
            .any(|range| range.LowVal.len() > 1 && range.LowVal[1].GetString() == "pp")
    );
    assert_eq!(
        ranges
            .iter()
            .map(|range| range.String())
            .collect::<Vec<_>>()
            .join(", "),
        "[5 \"pp\",5 +inf], (5,+inf]"
    );
    let path = planutil::AccessPath {
        Index: Some(model::IndexInfo {
            ID: 1,
            ..Default::default()
        }),
        IdxCols: columns.clone(),
        IdxColLens: vec![-1, 2, -1],
        Ranges: ranges.0.clone(),
        AccessConds: filters.clone(),
        TableFilters: filters.clone(),
        IsDNFCond: true,
        MinAccessCondsForDNFCond: min_access as usize,
        ..Default::default()
    };
    let cached_estimate = Selectivity(&context, &coll, &filters, &[&path]).unwrap();
    let scan_ranges = path.Ranges.iter().collect::<Vec<_>>();
    let scan_count = GetRowCountByIndexRanges(&context, &coll, 1, &scan_ranges, &column_refs)
        .unwrap()
        .Est;
    assert_eq!(scan_count, 50.0);
    assert_eq!(cached_estimate, 0.4);
    // A prefix widens only its own dimension; the full predicate is retained.
    for dimension in [2, 3] {
        let equality = (0..dimension)
            .map(|offset| compare(offset, ast::EQ))
            .collect::<Vec<_>>();
        let (_, ranges, _, _, _) = getMaskAndRanges(
            &context,
            &equality,
            ranger::IndexRangeType,
            &[-1, 2, -1][..dimension],
            None,
            &columns[..dimension],
        )
        .unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].LowVal.len(), dimension);
        assert_eq!(ranges[0].LowVal[1].GetString(), "pp");
        if dimension == 3 {
            assert_eq!(ranges[0].LowVal[2].GetInt64(), 55);
        }
    }
}

fn low_ndv_column_stats(id: i64, rows: i64, ndv: i64) -> statistics::Column {
    let field_type = types::NewFieldType(mysql::TypeLonglong);
    let mut histogram = statistics::NewHistogram(id, ndv, 0, 0, &field_type, 1, 0);
    histogram.AppendBucket(
        &types::NewIntDatum(1),
        &types::NewIntDatum(ndv),
        rows,
        rows / ndv,
    );
    statistics::Column {
        CMSketch: None,
        TopN: None,
        FMSketch: None,
        Info: None,
        Histogram: histogram,
        StatsLoadedStatus: statistics::NewStatsFullLoadStatus(),
        PhysicalID: 1,
        StatsVer: statistics::Version2 as i64,
        IsHandle: false,
    }
}

fn missing_index_low_ndv_fixture(
    columns: usize,
) -> (
    RangeTestContext,
    Box<statistics::HistColl>,
    Vec<expression::Column>,
    ranger::Range,
) {
    let context = RangeTestContext::default();
    let mut coll = statistics::NewHistColl(1, 1_000, 0, columns, 0);
    let idx_columns = (1..=columns)
        .map(|id| column(id as i64, id as i64))
        .collect::<Vec<_>>();
    for id in 1..=columns {
        coll.SetCol(
            id as i64,
            Box::new(low_ndv_column_stats(id as i64, 1_000, 10)),
        );
    }
    let range = ranger::Range {
        LowVal: vec![types::NewIntDatum(10); columns],
        HighVal: vec![types::NewIntDatum(10); columns],
        Collators: collate::GetBinaryCollatorSlice(columns),
        ..Default::default()
    };
    (context, coll, idx_columns, range)
}

fn estimate_missing_index_from_columns(columns: usize) -> statistics::RowEstimate {
    let (context, coll, idx_columns, range) = missing_index_low_ndv_fixture(columns);
    let column_refs = idx_columns.iter().collect::<Vec<_>>();
    GetRowCountByIndexRanges(&context, &coll, 999, &[&range], &column_refs)
        .expect("missing index should be estimable from column statistics")
}

#[test]
#[allow(non_snake_case)]
fn TestNewIndexWithoutStats() {
    let estimate = estimate_missing_index_from_columns(2);
    assert!(estimate.Est > 10.0, "estimate={estimate:?}");
    assert!(estimate.Est < 100.0, "estimate={estimate:?}");
}

#[test]
#[allow(non_snake_case)]
fn TestIssue57948() {
    let context = RangeTestContext::default();
    let coll = statistics::NewHistColl(1, 1_000, 0, 0, 0);
    let idx_column = column(1, 1);
    let range = ranger::Range {
        LowVal: vec![types::NewIntDatum(5)],
        HighVal: vec![types::NewIntDatum(5)],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Default::default()
    };
    let estimate = GetRowCountByIndexRanges(&context, &coll, 999, &[&range], &[&idx_column])
        .expect("an entirely missing-statistics index still uses pseudo estimation");
    assert!(estimate.Est > 0.0 && estimate.Est <= 1_000.0);
}

#[test]
#[allow(non_snake_case)]
fn TestIssue72561() {
    let context = RangeTestContext::default();
    let mut coll = statistics::NewHistColl(1, 1_800, 0, 1, 0);
    coll.SetCol(1, Box::new(low_ndv_column_stats(1, 1_800, 1_800)));
    let index_column = column(2, 2);
    let ranges = (0..900)
        .map(|value| ranger::Range {
            LowVal: vec![types::NewIntDatum(value)],
            HighVal: vec![types::NewIntDatum(value)],
            Collators: collate::GetBinaryCollatorSlice(1),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    for (points, expected) in [(900, 1_620.0), (300, 540.0), (1, 1.8)] {
        let ranges = ranges[..points].iter().collect::<Vec<_>>();
        let estimate =
            GetRowCountByIndexRanges(&context, &coll, 999, &ranges, &[&index_column]).unwrap();
        assert!(
            (estimate.Est - expected).abs() < 1e-8,
            "points={points}, estimate={estimate:?}"
        );
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMissingStatsIndexUsesColumnStats() {
    let (_, coll, idx_columns, range) = missing_index_low_ndv_fixture(3);
    let column_refs = idx_columns.iter().collect::<Vec<_>>();
    assert!(allColumnsHaveStats(&coll, &column_refs, range.LowVal.len()));
    let estimate = estimate_missing_index_from_columns(3);
    assert!(estimate.Est > 10.0, "estimate={estimate:?}");
}

#[test]
#[allow(non_snake_case)]
fn TestNewIndexWithLowNDVColumnStats() {
    let estimate = estimate_missing_index_from_columns(3);
    let expected = 1_000.0 * 0.1 * 0.1_f64.sqrt() * 0.1_f64.sqrt().sqrt();
    assert!(
        (estimate.Est - expected).abs() < 1e-9,
        "expected={expected}, estimate={estimate:?}"
    );
}

#[test]
#[allow(non_snake_case)]
fn TestMissingStatsIndexRangeMaxIncludesTopN() {
    let mut context = RangeTestContext::default();
    context.vars.RiskRangeSkewRatio = 0.0;
    let mut coll = statistics::NewHistColl(1, 1_000, 0, 2, 0);
    coll.CanNotTriggerLoad = true;
    let column_stats = |id, ndv, lower, upper, count, repeat, entries: &[(i64, u64)]| {
        let field = types::NewFieldType(mysql::TypeLonglong);
        let mut histogram = statistics::NewHistogram(id, ndv, 0, 0, &field, 1, 0);
        histogram.AppendBucket(
            &types::NewIntDatum(lower),
            &types::NewIntDatum(upper),
            count,
            repeat,
        );
        let mut top = statistics::NewTopN(entries.len());
        for &(value, frequency) in entries {
            let key = codec::EncodeKey(chrono_tz::UTC, Vec::new(), vec![types::NewIntDatum(value)])
                .unwrap();
            top.AppendTopN(key, frequency);
        }
        Box::new(statistics::Column {
            Histogram: histogram,
            Info: Some(statistics::ColumnInfo {
                ID: id,
                Name: String::new(),
                FieldType: *field,
                IsPrimaryKey: false,
            }),
            TopN: Some(top),
            StatsLoadedStatus: statistics::NewStatsFullLoadStatus(),
            StatsVer: statistics::Version2 as i64,
            PhysicalID: 1,
            CMSketch: None,
            FMSketch: None,
            IsHandle: false,
        })
    };
    coll.SetCol(1, column_stats(1, 2, 2, 2, 100, 100, &[(1, 900)]));
    coll.SetCol(2, column_stats(2, 101, 0, 100, 700, 10, &[(15, 300)]));

    // a = 1 AND 10 <= b < 20 命中 TopN 值 15，排除桶末值 100。
    let column_range = ranger::Range {
        LowVal: vec![types::NewIntDatum(10)],
        HighVal: vec![types::NewIntDatum(20)],
        HighExclude: true,
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Default::default()
    };
    let index_range = |low, high| ranger::Range {
        LowVal: vec![types::NewIntDatum(1), types::NewIntDatum(low)],
        HighVal: vec![types::NewIntDatum(1), types::NewIntDatum(high)],
        HighExclude: true,
        Collators: collate::GetBinaryCollatorSlice(2),
        ..Default::default()
    };
    let first = index_range(10, 20);
    let col = GetRowCountByColumnRanges(&context, &coll, 2, &[&column_range], false).unwrap();
    assert!((col.Est - 369.0).abs() < 1e-9, "{col:?}");
    assert!((col.MinEst - 69.0).abs() < 1e-9, "{col:?}");
    assert_eq!(col.MaxEst, 990.0);

    let columns = [&column(1, 1), &column(2, 2)];
    let index = GetRowCountByIndexRanges(&context, &coll, 3, &[&first], &columns).unwrap();
    assert!((index.Est - 369.0 * 0.9_f64.sqrt()).abs() < 1e-9, "{index:?}");
    assert_eq!(index.MaxEst, 900.0);

    // 两段不相交的范围共享同一桶，合计上界不能超过表行数。
    coll.SetCol(
        2,
        column_stats(2, 103, 0, 100, 400, 10, &[(15, 300), (35, 300)]),
    );
    let other = index_range(30, 40);
    let index = GetRowCountByIndexRanges(&context, &coll, 3, &[&first, &other], &columns).unwrap();
    assert!(
        (index.Est - 2.0 * 339.0 * 0.9_f64.sqrt()).abs() < 1e-9,
        "{index:?}"
    );
    assert_eq!(index.MaxEst, 1_000.0);
}

#[test]
#[allow(non_snake_case)]
fn TestMissingStatsIndexWithVirtualColumn() {
    let context = RangeTestContext::default();
    let mut coll = statistics::NewHistColl(1, 1_000, 0, 1, 0);
    coll.SetCol(2, Box::new(low_ndv_column_stats(2, 1_000, 10)));
    let mut virtual_column = column(1, 1);
    virtual_column.VirtualExpr = Some(Box::new(expression::NewInt64Const(1)));
    let ordinary_column = column(2, 2);
    let idx_columns = [&virtual_column, &ordinary_column];
    let range = ranger::Range {
        LowVal: vec![types::NewIntDatum(1), types::NewIntDatum(10)],
        HighVal: vec![types::NewIntDatum(1), types::NewIntDatum(10)],
        Collators: collate::GetBinaryCollatorSlice(2),
        ..Default::default()
    };
    assert!(!allColumnsHaveStats(&coll, &idx_columns, 2));
    let estimate = GetRowCountByIndexRanges(&context, &coll, 999, &[&range], &idx_columns)
        .expect("virtual-column gaps must fall back to the per-column pseudo path");
    let (skipping_virtual, _, _, success) =
        expBackoffEstimationByColIDs(&context, &coll, &[1, 2], 0, 2, false, &range, &idx_columns)
            .unwrap();
    assert!(success);
    assert!(estimate.Est < skipping_virtual * 1_000.0);
}

#[test]
#[allow(non_snake_case)]
fn TestIssue71999() {
    let (_, coll, idx_columns, _) = missing_index_low_ndv_fixture(1);
    let refs = idx_columns.iter().collect::<Vec<_>>();
    assert!(
        !allColumnsHaveStats(&coll, &refs, 2),
        "an access prefix wider than the known index columns must stay missing"
    );
}

/// Issue #73342. Run against an isolated Rust server with statistics enabled.
#[test]
#[ignore = "requires mysql CLI and an isolated AsterSQL server on ASTERSQL_TEST_MYSQL_PORT"]
fn TestOrderingIdxSelectivityRatioForSemiMergeJoin() {
    let port = std::env::var("ASTERSQL_TEST_MYSQL_PORT").expect("isolated server port");
    let database = format!("semi_merge_{}", std::process::id());
    let mut sql = format!(
        "create database {database}; use {database};
         create table t (id bigint primary key, state varchar(20) not null, key idx_state (state));
         create table s (id bigint auto_increment primary key, t_id bigint not null, unique key uk_t_id (t_id));
         set @@session.cte_max_recursion_depth = 20000;
         insert into t with recursive c(x) as (select 1 union all select x + 1 from c where x < 20000)
           select x, case when x > 19800 then 'pending' when x % 5 = 0 then 'cancelled' else 'done' end from c;
         insert into s (t_id) select id from t where state = 'cancelled';
         analyze table t, s;"
    );
    let anti =
        "from t where t.state = 'pending' and not exists (select 1 from s where s.t_id = t.id)";
    let semi =
        "from t where t.state = 'cancelled' and exists (select 1 from s where s.t_id = t.id)";
    let hint = "/*+ merge_join(t, s@sel_2) */";
    for filter in [anti, semi] {
        for ratio in ["-1", "0", "0.5", "1"] {
            sql.push_str(&format!(
                "set @@session.tidb_opt_ordering_index_selectivity_ratio = {ratio};
                 select '__case__';
                 explain format=verbose select {hint} 1 {filter} limit 1;"
            ));
        }
    }
    sql.push_str(&format!(
        "set @@session.tidb_opt_ordering_index_selectivity_ratio = 0.5;
         select '__case__';
         select {hint} t.id {semi} order by t.id limit 1;
         set @@session.tidb_opt_ordering_index_selectivity_ratio = 0.1;
         select '__case__';
         explain select 1 {anti} limit 1;
         drop database {database};"
    ));
    let mysql = std::env::var_os("ASTERSQL_TEST_MYSQL_BIN").unwrap_or_else(|| "mysql".into());
    let output = std::process::Command::new(mysql)
        .args([
            "--no-defaults",
            "--protocol=TCP",
            "--host=127.0.0.1",
            "--user=root",
            "--password=",
            "--batch",
            "--skip-column-names",
            "--port",
            &port,
            "--execute",
            &sql,
        ])
        .output()
        .expect("execute mysql");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut cases = stdout.split("__case__\n").skip(1);
    for filter in [anti, semi] {
        let [disabled, zero, half, full] = ["-1", "0", "0.5", "1"].map(|ratio| {
            let plan = cases.next().expect("verbose plan");
            assert!(
                plan.lines()
                    .any(|row| row.split('\t').next().unwrap().contains("MergeJoin")),
                "{filter}, ratio={ratio}: {plan}"
            );
            plan.lines()
                .next()
                .unwrap()
                .split('\t')
                .nth(2)
                .unwrap()
                .parse::<f64>()
                .unwrap()
        });
        assert_eq!(disabled, zero, "{filter}");
        assert!(
            disabled < half && half < full,
            "{filter}: {disabled}, {half}, {full}"
        );
    }
    assert_eq!(cases.next().unwrap().trim(), "5");
    let plan = cases.next().unwrap();
    assert!(plan.contains("IndexJoin"), "{plan}");
}
