// Copyright 2026 AsterSQL.
// Copyright 2020 PingCAP, Inc.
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

// FindBestTask 代价枚举与强制排序（enforcer）相关单元测试。
//
// 覆盖：代价溢出不使 Task 失效、仅在允许时插入 Sort enforcer、
// Hint 强制选用计划、以及 Hint 不适用时回退并告警。

use std::{any::Any, cell::Cell, rc::Rc};

use logicalop_dependency::{
    BaseLogicalPlan, LogicalJoin, LogicalPlan as CanonicalLogicalPlan, LogicalTableDual,
};

use crate::find_best_task::{
    AccessPath, DataSource, Datum, IndexInfo, LogicalPlan, PhysicalProperty, PlanAlternative,
    Range, SortItem, candidatePath, compareCandidates, compareEqOrIn, convertToIndexMergeScan,
    convertToPointGet, enumeratePhysicalPlans4TaskHelper, findBestTask, getTaskPlanCost,
    isCandidatesPseudo, mockLogicalPlan4Test, skylinePruning,
};
use crate::task::{
    Expression, PlanKind, PlanNode, StatsInfo, StoreType, Task, TaskType,
    attach2Task4PhysicalSelection,
};

struct FdCountingChild {
    dual: LogicalTableDual,
    calls: Rc<Cell<usize>>,
    dependencies: funcdep_dependency::FDSet,
}

impl CanonicalLogicalPlan for FdCountingChild {
    fn as_any(&self) -> &dyn Any {
        &self.dual
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        &mut self.dual
    }

    fn base(&self) -> &BaseLogicalPlan {
        self.dual.base()
    }

    fn base_mut(&mut self) -> &mut BaseLogicalPlan {
        self.dual.base_mut()
    }

    fn ExtractFD(&mut self) -> &funcdep_dependency::FDSet {
        self.calls.set(self.calls.get() + 1);
        &self.dependencies
    }
}

/// Go TestFindBestTaskSuite/MergeJoinLazyFD, plus mixed order and cache reuse.
#[test]
fn TestFindBestTaskSuiteMergeJoinLazyFD() {
    use expression_dependency::{Column, NewFunction, NewSchema, mysql, types};
    use property_dependency::{NewPhysicalProperty, RootTaskType, SortItem};

    let context = crate::cbo_test::cbo_plan_context();
    for (case, ordered_candidates, sorted, mixed, want_merges, want_extractions) in [
        ("no merge join candidate", 0, true, false, 0, 0),
        ("candidate without required order", 1, false, false, 1, 0),
        ("candidate with required order", 1, true, false, 1, 1),
        ("candidate with mixed directions", 1, true, true, 0, 0),
        (
            "ordered candidates share an extraction",
            2,
            true,
            false,
            2,
            1,
        ),
    ] {
        let [left_key, right_key] =
            [1, 2].map(|id| Column::new(*types::NewFieldType(mysql::TypeLonglong), id, id, 0));
        let [left_calls, right_calls] = [Rc::new(Cell::new(0)), Rc::new(Cell::new(0))];
        let make_child = |key: &Column, calls: &Rc<Cell<usize>>| {
            let mut dual = LogicalTableDual {
                RowCount: 1,
                ..Default::default()
            }
            .Init(context.clone(), 0);
            dual.SetSchema(NewSchema(vec![key.clone()]));
            Box::new(FdCountingChild {
                dual,
                calls: calls.clone(),
                dependencies: Default::default(),
            }) as Box<dyn CanonicalLogicalPlan>
        };
        let mut join = LogicalJoin::default().Init(context.clone(), 0);
        join.SetChildren(vec![
            make_child(&left_key, &left_calls),
            make_child(&right_key, &right_calls),
        ]);
        join.SetSchema(NewSchema(vec![left_key.clone(), right_key.clone()]));
        join.SetStats(property_dependency::StatsInfo {
            RowCount: 100.0,
            ..Default::default()
        });
        join.EqualConditions.push(
            NewFunction(
                context.GetExprCtx(),
                parser_ast_dependency::EQ,
                *types::NewFieldType(mysql::TypeTiny),
                vec![Box::new(left_key.clone()), Box::new(right_key.clone())],
            )
            .expect("the join keys form a valid equality"),
        );
        if ordered_candidates > 0 {
            join.LeftProperties = vec![vec![left_key.clone()]; ordered_candidates];
            join.RightProperties = vec![vec![right_key.clone()]];
        }
        let mut prop = if sorted {
            NewPhysicalProperty(RootTaskType, &[left_key], false, f64::MAX, false)
        } else {
            NewPhysicalProperty(RootTaskType, &[], false, f64::MAX, false)
        };
        if mixed {
            prop.SortItems.push(SortItem {
                Col: right_key,
                Desc: true,
            });
        }

        let candidates = physicalop_dependency::GetMergeJoinCandidates(&mut join, &prop);

        assert_eq!(candidates.len(), want_merges, "{case}");
        assert_eq!(left_calls.get(), want_extractions, "{case}: left child");
        assert_eq!(right_calls.get(), want_extractions, "{case}: right child");
        if sorted && want_merges == 1 {
            physicalop_dependency::ResetCanonicalTaskCache();
            let task = physicalop_dependency::CanonicalFindBestTaskRouter(&mut join, &prop)
                .expect("ordered MergeJoin is available through the canonical router");
            assert!(
                task.plan()
                    .as_any()
                    .is::<physicalop_dependency::PhysicalMergeJoin>()
            );
            assert_eq!(
                left_calls.get(),
                2,
                "canonical routing extracts left FDs once"
            );
            assert_eq!(
                right_calls.get(),
                2,
                "canonical routing extracts right FDs once"
            );
        }
    }
}

/// 构造带排序项与 enforcer 开关的物理属性。
fn property(items: &[(usize, bool)], can_add_enforcer: bool) -> PhysicalProperty {
    PhysicalProperty {
        sort_items: items
            .iter()
            .map(|(column, desc)| SortItem {
                column: *column,
                desc: *desc,
            })
            .collect(),
        can_add_enforcer,
        ..PhysicalProperty::default()
    }
}

/// 从 Root Task 取出根计划节点；非 Root 则 panic。
fn root_plan(task: &Task) -> &crate::task::PlanNode {
    let Task::Root {
        plan: Some(plan), ..
    } = task
    else {
        panic!("expected a valid root task");
    };
    plan
}

#[test]
fn test_convert_to_index_merge_scan_commit_2f3a066() {
    let covered = Expression {
        name: "json-overlaps:[1,3,7]".into(),
        column: Some(7),
        ..Expression::default()
    };
    let residual = Expression {
        name: "json-overlaps:[2,6]".into(),
        column: Some(7),
        ..Expression::default()
    };
    let candidate = candidatePath {
        path: AccessPath {
            partial_index_paths: vec![AccessPath {
                index: Some(IndexInfo {
                    columns: vec![7],
                    prefix_lengths: vec![None],
                    unique: false,
                    global: false,
                    multi_valued: true,
                    vector: false,
                }),
                ranges: vec![Range {
                    low: vec![Datum::Int(1)],
                    high: vec![Datum::Int(1)],
                    ..Range::default()
                }],
                ..AccessPath::default()
            }],
            index_merge_mv_covered_conditions: vec![covered.clone()],
            ..AccessPath::default()
        },
        accessCondsColMap: Default::default(),
        indexCondsColMap: Default::default(),
        matchPropResult: Default::default(),
        matchedSortCols: Vec::new(),
        partialOrderMatchResult: Default::default(),
        matchWithAdvisorySortItems: false,
        partialPathMatchResults: Vec::new(),
        indexJoinCols: 0,
        countAfterAccess4IndexJoin: 0.0,
        countAfterAccess4IndexJoinOK: false,
        isFullRange: false,
        eqOrInCount: 0,
    };
    let task = convertToIndexMergeScan(
        &DataSource::default(),
        &PhysicalProperty::default(),
        &candidate,
    );
    assert_eq!(root_plan(&task).kind, PlanKind::IndexMergeReader);

    let mut selection = PlanNode::new(PlanKind::Selection);
    selection.conditions = vec![covered.clone()];
    let without_recheck = attach2Task4PhysicalSelection(selection, vec![task.clone()]);
    assert_eq!(root_plan(&without_recheck).kind, PlanKind::IndexMergeReader);

    let mut selection = PlanNode::new(PlanKind::Selection);
    selection.conditions = vec![covered.clone(), residual.clone()];
    let residual_only = attach2Task4PhysicalSelection(selection, vec![task.clone()]);
    assert_eq!(root_plan(&residual_only).kind, PlanKind::Selection);
    assert_eq!(root_plan(&residual_only).conditions.len(), 1);
    assert_eq!(root_plan(&residual_only).conditions[0].name, residual.name);

    let mut projection = PlanNode::new(PlanKind::Projection);
    projection.children = vec![root_plan(&task).clone()];
    let mut selection = PlanNode::new(PlanKind::Selection);
    selection.conditions = vec![covered.clone()];
    let through_projection = attach2Task4PhysicalSelection(selection, vec![Task::root(projection)]);
    assert_eq!(root_plan(&through_projection).kind, PlanKind::Projection);

    let mut union_scan = PlanNode::new(PlanKind::UnionScan);
    union_scan.children = vec![root_plan(&task).clone()];
    let mut selection = PlanNode::new(PlanKind::Selection);
    selection.conditions = vec![covered];
    let kept_above_union = attach2Task4PhysicalSelection(selection, vec![Task::root(union_scan)]);
    assert_eq!(root_plan(&kept_above_union).kind, PlanKind::Selection);
    assert_eq!(root_plan(&kept_above_union).conditions.len(), 1);
    assert_eq!(
        root_plan(&kept_above_union).children[0].kind,
        PlanKind::UnionScan
    );
}

/// Go 1139439f13: PointGet must resolve an integer handle against the current
/// DataSource schema instead of reusing the handle column's stale table offset.
#[test]
fn point_get_resolves_non_first_integer_handle_against_current_schema() {
    let data_source = DataSource {
        columns: vec![101, 103, 102],
        handle_columns: vec![102],
        schema: vec![
            crate::task::FieldType {
                code: crate::task::TypeCode::Int,
                flen: 11,
                decimal: 0,
                unsigned: false,
            };
            3
        ],
        ..DataSource::default()
    };
    let candidate = candidatePath {
        path: AccessPath {
            is_int_handle: true,
            ranges: vec![Range {
                low: vec![Datum::Int(13)],
                high: vec![Datum::Int(13)],
                ..Range::default()
            }],
            count_after_access: 1.0,
            ..AccessPath::default()
        },
        accessCondsColMap: Default::default(),
        indexCondsColMap: Default::default(),
        matchPropResult: Default::default(),
        matchedSortCols: Vec::new(),
        partialOrderMatchResult: Default::default(),
        matchWithAdvisorySortItems: false,
        partialPathMatchResults: Vec::new(),
        indexJoinCols: 0,
        countAfterAccess4IndexJoin: 0.0,
        countAfterAccess4IndexJoinOK: false,
        isFullRange: false,
        eqOrInCount: 0,
    };

    let task = convertToPointGet(&data_source, &PhysicalProperty::default(), &candidate);

    assert_eq!(root_plan(&task).handle_col_offset, Some(2));
}

/// 代价溢出时应夹到 f64::MAX，且 Task 仍有效。
#[test]
fn cost_overflow_does_not_turn_a_task_invalid() {
    let mut logical = mockLogicalPlan4Test {
        costOverflow: true,
        ..mockLogicalPlan4Test::Init()
    };
    let task = logical.FindBestTask(&PhysicalProperty::default(), 1);

    assert!(!task.is_invalid());
    let (cost, invalid) = getTaskPlanCost(&task, 1);
    assert!(!invalid);
    assert_eq!(cost, f64::MAX);
}

/// 不允许加 enforcer 时混合排序属性导致无效；允许时插入 Sort。
#[test]
fn enforced_property_is_used_only_when_allowed() {
    let mixed_order = [(1, false), (2, true)];
    let mut logical = mockLogicalPlan4Test::Init();
    let task = logical.FindBestTask(&property(&mixed_order, false), 1);
    assert!(task.is_invalid());

    let mut logical = mockLogicalPlan4Test::Init();
    let task = logical.FindBestTask(&property(&mixed_order, true), 1);
    let plan = root_plan(&task);
    assert_eq!(plan.kind, PlanKind::Sort);
    assert_eq!(plan.by_items.len(), 2);
    assert_eq!(plan.by_items[0].column, Some(1));
    assert_eq!(plan.by_items[0].name, "asc");
    assert_eq!(plan.by_items[1].column, Some(2));
    assert_eq!(plan.by_items[1].name, "desc");
}

/// 有 Hint 指向 plan2 且可生成时，即使禁止普通 enforcer 也会强制 Sort+plan2。
#[test]
fn hinted_plan_is_enforced_even_when_the_property_disallows_a_normal_enforcer() {
    for can_add_enforcer in [true, false] {
        let mut logical = mockLogicalPlan4Test {
            hasHintForPlan2: true,
            canGeneratePlan2: true,
            ..mockLogicalPlan4Test::Init()
        };
        let task = logical.FindBestTask(&property(&[(1, false)], can_add_enforcer), 1);
        let sort = root_plan(&task);
        assert_eq!(sort.kind, PlanKind::Sort);
        assert_eq!(sort.children.len(), 1);
        assert_eq!(
            sort.children[0].kind,
            PlanKind::Other("mockPhysicalPlan2".to_owned())
        );
    }
}

/// Hint 指向不可生成的 plan2 时告警一次，并回退到可匹配的 plan1。
#[test]
fn inapplicable_hint_warns_and_falls_back_to_matching_plan() {
    for can_add_enforcer in [false, true] {
        let mut logical = mockLogicalPlan4Test {
            hasHintForPlan2: true,
            canGeneratePlan2: false,
            ..mockLogicalPlan4Test::Init()
        };
        let task = logical.FindBestTask(&property(&[(1, false)], can_add_enforcer), 1);
        assert_eq!(logical.warning_count, 1);
        assert_eq!(
            root_plan(&task).kind,
            PlanKind::Other("mockPhysicalPlan1".to_owned())
        );
    }
}

/// Go 211cdaee442: NominalSort is eliminated after asking its child for order,
/// so the enumerator must keep the Window child as-is instead of replacing it
/// with a shuffle-optimized task under an empty parent property.
#[test]
fn test_enumerate_physical_plans4_task_helper_commit_211cdae() {
    let data_source = LogicalPlan {
        data_source: Some(DataSource {
            paths: vec![AccessPath {
                count_after_access: 5.0,
                ..AccessPath::default()
            }],
            stats: StatsInfo {
                row_count: 5.0,
                ..StatsInfo::default()
            },
            ..DataSource::default()
        }),
        ..LogicalPlan::default()
    };
    let window = LogicalPlan {
        children: vec![data_source],
        alternatives: vec![vec![PlanAlternative {
            plan: PlanNode::new(PlanKind::Window),
            child_properties: vec![PhysicalProperty::default()],
            hint: false,
            preferred: false,
        }]],
        ..LogicalPlan::default()
    };
    let logical = LogicalPlan {
        children: vec![window],
        ..LogicalPlan::default()
    };
    let nominal_sort = PlanAlternative {
        plan: PlanNode::new(PlanKind::NominalSort),
        child_properties: vec![PhysicalProperty {
            sort_items: vec![SortItem {
                column: 0,
                desc: false,
            }],
            ..PhysicalProperty::default()
        }],
        hint: false,
        preferred: false,
    };

    let (task, hinted) = enumeratePhysicalPlans4TaskHelper(
        &logical,
        &[nominal_sort],
        &PhysicalProperty::default(),
        false,
        1,
    );

    assert!(!hinted);
    let plan = root_plan(&task);
    assert_eq!(plan.kind, PlanKind::Window);
    assert_eq!(plan.children.len(), 1);
    assert_eq!(plan.children[0].kind, PlanKind::TableScan);
}

/// 不同 MPP 分区要求不能命中同一个 FindBestTask 缓存项。
#[test]
fn cache_key_distinguishes_mpp_partition_requirement() {
    let mut logical = LogicalPlan {
        data_source: Some(DataSource {
            paths: vec![AccessPath {
                store: Some(StoreType::TiFlash),
                count_after_access: 1.0,
                ..AccessPath::default()
            }],
            stats: StatsInfo {
                row_count: 1.0,
                ..StatsInfo::default()
            },
            mpp_allowed: true,
            ..DataSource::default()
        }),
        ..LogicalPlan::default()
    };
    let any_partition = PhysicalProperty {
        task_type: TaskType::Mpp,
        mpp_partition_any: true,
        ..PhysicalProperty::default()
    };
    let required_partition = PhysicalProperty {
        mpp_partition_any: false,
        ..any_partition.clone()
    };

    assert!(!findBestTask(&mut logical, &any_partition, 1).is_invalid());
    assert!(findBestTask(&mut logical, &required_partition, 1).is_invalid());
}

fn index_join_candidate(count: f64, adjusted: f64, adjusted_ok: bool) -> candidatePath {
    candidatePath {
        path: AccessPath {
            count_after_access: count,
            ..AccessPath::default()
        },
        countAfterAccess4IndexJoin: adjusted,
        countAfterAccess4IndexJoinOK: adjusted_ok,
        indexJoinCols: 1,
        accessCondsColMap: Default::default(),
        indexCondsColMap: Default::default(),
        matchPropResult: Default::default(),
        matchedSortCols: Vec::new(),
        partialOrderMatchResult: Default::default(),
        matchWithAdvisorySortItems: false,
        partialPathMatchResults: Vec::new(),
        isFullRange: false,
        eqOrInCount: 0,
    }
}

/// IndexJoin skyline pruning must compare the per-probe access count after the join-key NDV.
#[test]
fn index_join_skyline_uses_adjusted_count_after_access() {
    let ds = DataSource::default();
    let prop = PhysicalProperty::default();
    let current = index_join_candidate(10_000_000.0, 101.0, true);
    let best = index_join_candidate(202_000.0, 202_000.0, true);

    assert_eq!(compareCandidates(&ds, &prop, &current, &best).0, 1);
}

/// Unstable join-key statistics must disable the empirical 1000x pruning rule.
#[test]
fn index_join_skyline_skips_unstable_adjusted_count() {
    let ds = DataSource::default();
    let prop = PhysicalProperty::default();
    let current = index_join_candidate(101.0, 101.0, false);
    let best = index_join_candidate(1_000_000.0, 1_000_000.0, true);

    assert_eq!(compareCandidates(&ds, &prop, &current, &best).0, 0);
}

fn range_count_candidate(eq_or_in_count: usize, range_count: usize) -> candidatePath {
    candidatePath {
        path: AccessPath {
            ranges: vec![Range::default(); range_count],
            ..AccessPath::default()
        },
        accessCondsColMap: Default::default(),
        indexCondsColMap: Default::default(),
        matchPropResult: Default::default(),
        matchedSortCols: Vec::new(),
        partialOrderMatchResult: Default::default(),
        matchWithAdvisorySortItems: false,
        partialPathMatchResults: Vec::new(),
        indexJoinCols: 0,
        countAfterAccess4IndexJoin: 0.0,
        countAfterAccess4IndexJoinOK: false,
        isFullRange: false,
        eqOrInCount: eq_or_in_count,
    }
}

/// Go `testRangeCountComparison`: equality/IN preference is disabled only when
/// the stronger candidate exceeds the configured range-count threshold.
#[test]
fn range_count_threshold_limits_equality_in_preference() {
    let cases = [
        ("disabled", 0, 1001, 1, 3, 2, 1),
        ("below threshold", 1000, 999, 1, 3, 2, 1),
        ("at threshold", 1000, 1000, 1, 3, 2, 1),
        ("above threshold", 1000, 1001, 1, 3, 2, 0),
        ("both above threshold", 1000, 1001, 1002, 3, 2, 0),
        (
            "only weaker candidate above threshold",
            1000,
            1,
            1001,
            3,
            2,
            1,
        ),
        ("equal predicate counts", 1000, 1001, 1, 2, 2, 0),
        ("single range", 1, 1, 1, 3, 2, 1),
    ];

    for (name, threshold, lhs_ranges, rhs_ranges, lhs_count, rhs_count, expected) in cases {
        let mut lhs = range_count_candidate(lhs_count, lhs_ranges);
        let rhs = range_count_candidate(rhs_count, rhs_ranges);
        assert_eq!(compareEqOrIn(&lhs, &rhs, threshold), expected, "{name}");
        assert_eq!(
            compareEqOrIn(&rhs, &lhs, threshold),
            -expected,
            "{name} reversed"
        );

        lhs.path.partial_index_paths.push(AccessPath::default());
        assert_eq!(
            compareEqOrIn(&lhs, &rhs, threshold),
            0,
            "{name} index merge"
        );
        assert_eq!(
            compareEqOrIn(&rhs, &lhs, threshold),
            0,
            "{name} reversed index merge"
        );
    }

    let lhs = range_count_candidate(3, 1001);
    let rhs = range_count_candidate(2, 1);
    for (threshold, expected) in [(0, 1), (1001, 1), (1000, 0)] {
        let ds = DataSource {
            range_max_count: threshold,
            ..DataSource::default()
        };
        assert_eq!(
            compareCandidates(&ds, &PhysicalProperty::default(), &lhs, &rhs).0,
            expected,
            "skyline threshold={threshold}"
        );
        assert_eq!(
            compareCandidates(&ds, &PhysicalProperty::default(), &rhs, &lhs).0,
            -expected,
            "reversed skyline threshold={threshold}"
        );
    }
}

fn skyline_index_candidate(
    columns: &[usize],
    eq_or_in_count: usize,
    count_after_access: f64,
) -> candidatePath {
    candidatePath {
        path: AccessPath {
            index: Some(IndexInfo {
                columns: columns.to_vec(),
                prefix_lengths: vec![None; columns.len()],
                unique: false,
                global: false,
                multi_valued: false,
                vector: false,
            }),
            ranges: vec![Range::default()],
            count_after_access,
            is_single_scan: true,
            ..AccessPath::default()
        },
        accessCondsColMap: columns.iter().map(|column| (*column, 1)).collect(),
        indexCondsColMap: Default::default(),
        matchPropResult: Default::default(),
        matchedSortCols: Vec::new(),
        partialOrderMatchResult: Default::default(),
        matchWithAdvisorySortItems: false,
        partialPathMatchResults: Vec::new(),
        indexJoinCols: 0,
        countAfterAccess4IndexJoin: 0.0,
        countAfterAccess4IndexJoinOK: false,
        isFullRange: false,
        eqOrInCount: eq_or_in_count,
    }
}

/// Go `TestFindBestTaskSuite/MissingStatsIndexVsFullScan` plus the access-map
/// guard added by issue 71999.
#[test]
#[allow(non_snake_case)]
fn TestFindBestTaskSuite() {
    let mut ds = DataSource::default();
    ds.index_pseudo.insert(1);
    let missing_index = skyline_index_candidate(&[1, 2], 2, 10.0);
    let table = candidatePath {
        path: AccessPath {
            is_int_handle: true,
            is_single_scan: true,
            ranges: vec![Range::default()],
            count_after_access: 1_000.0,
            ..AccessPath::default()
        },
        accessCondsColMap: Default::default(),
        indexCondsColMap: Default::default(),
        matchPropResult: Default::default(),
        matchedSortCols: Vec::new(),
        partialOrderMatchResult: Default::default(),
        matchWithAdvisorySortItems: false,
        partialPathMatchResults: Vec::new(),
        indexJoinCols: 0,
        countAfterAccess4IndexJoin: 0.0,
        countAfterAccess4IndexJoinOK: false,
        isFullRange: false,
        eqOrInCount: 0,
    };

    assert_eq!(
        compareCandidates(&ds, &PhysicalProperty::default(), &missing_index, &table),
        (1, true)
    );
    assert_eq!(
        compareCandidates(&ds, &PhysicalProperty::default(), &table, &missing_index),
        (-1, true)
    );

    let analyzed_different_index = skyline_index_candidate(&[4], 1, 1.0);
    assert_eq!(
        compareCandidates(
            &ds,
            &PhysicalProperty::default(),
            &missing_index,
            &analyzed_different_index,
        )
        .0,
        0,
        "incomparable access columns must not prune the analyzed index"
    );

    ds.column_stats.extend([1, 2]);
    assert_eq!(
        isCandidatesPseudo(&missing_index, &analyzed_different_index, &ds),
        (false, false),
        "complete access-column statistics make the missing index estimable"
    );
}

#[test]
fn test_compare_candidates_commit_79b6212() {
    let mut ds = DataSource::default();
    ds.index_pseudo.insert(1);
    let prop = PhysicalProperty::default();
    let mut broad = skyline_index_candidate(&[1, 2], 2, 900.0);
    broad.path.is_single_scan = false;
    broad.path.ranges = vec![Range::default(); 900];
    let table = crate::find_best_task::getTableCandidate(
        &ds,
        &AccessPath {
            is_int_handle: true,
            is_single_scan: true,
            count_after_access: 1_000.0,
            ..Default::default()
        },
        &prop,
    );
    for (rows, covering, limit, expected) in [
        (900.0, false, 1_000, (0, false)),
        (800.0, false, 1_000, (0, false)),
        (799.0, false, 1_000, (1, true)),
        (900.0, true, 1_000, (1, true)),
        (10.0, false, 900, (1, true)),
        (10.0, false, 899, (0, false)),
        (10.0, false, 0, (1, true)),
    ] {
        ds.range_max_count = limit;
        broad.path.is_single_scan = covering;
        broad.path.count_after_access = rows;
        assert_eq!(
            compareCandidates(&ds, &prop, &broad, &table),
            expected,
            "rows={rows}, covering={covering}, limit={limit}"
        );
        assert_eq!(
            compareCandidates(&ds, &prop, &table, &broad),
            (-expected.0, expected.1),
            "reversed: rows={rows}, covering={covering}, limit={limit}"
        );
    }
}

#[test]
fn test_compare_candidates_commit_79b6212_skyline() {
    let prop = PhysicalProperty::default();
    let table = AccessPath {
        is_int_handle: true,
        is_single_scan: true,
        count_after_access: 1_000.0,
        ..Default::default()
    };
    let eq = |column| Expression {
        name: "eq".into(),
        column: Some(column),
        ..Default::default()
    };
    let mut analyzed = skyline_index_candidate(&[2], 1, 1_000.0).path;
    analyzed.access_conditions = vec![Expression {
        name: "gt".into(),
        ..eq(2)
    }];
    analyzed.is_single_scan = false;
    // Keep the table and idx_b incomparable before idx_ab arrives.
    analyzed.min_count_after_access = 1.0;
    analyzed.max_count_after_access = 2_000.0;
    let mut broad = skyline_index_candidate(&[1, 2], 2, 900.0).path;
    broad.access_conditions = vec![eq(1), eq(2)];
    broad.is_single_scan = false;
    broad.ranges = vec![Range::default(); 900];

    let mut ds = DataSource {
        paths: vec![table, analyzed, broad],
        stats: StatsInfo {
            row_count: 1_000.0,
            ..Default::default()
        },
        index_pseudo: [1].into(),
        ..Default::default()
    };
    for reversed in [false, true] {
        let candidates = skylinePruning(&ds, &prop);
        assert_eq!(candidates.len(), 2, "reversed={reversed}");
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.path.is_table_path())
        );
        assert!(candidates.iter().any(|candidate| {
            candidate
                .path
                .index
                .as_ref()
                .is_some_and(|index| index.columns == [1, 2])
        }));
        ds.paths.swap(1, 2);
    }
}

/// Go e5c382810a only exempts the physical table ID for a single point.
#[test]
fn port_e5c382810a_physical_id_is_single_point_only() {
    let ds = DataSource {
        columns: vec![1, (-3_i64) as usize],
        partitioned: true,
        ..DataSource::default()
    };
    let mut path = AccessPath {
        is_int_handle: true,
        ranges: vec![Range {
            low: vec![Datum::Int(1)],
            high: vec![Datum::Int(1)],
            ..Range::default()
        }],
        ..AccessPath::default()
    };
    assert!(crate::find_best_task::isPointGetPath(&ds, &path));
    path.ranges.push(Range {
        low: vec![Datum::Int(2)],
        high: vec![Datum::Int(2)],
        ..Range::default()
    });
    assert!(!crate::find_best_task::isPointGetPath(&ds, &path));
    let public_ds = DataSource {
        columns: vec![1],
        ..ds
    };
    assert!(crate::find_best_task::isPointGetPath(&public_ds, &path));
}

fn duplicate_expression_index(columns: &[usize], prefix: &[Option<usize>]) -> AccessPath {
    AccessPath {
        index: Some(IndexInfo {
            columns: columns.to_vec(),
            prefix_lengths: prefix.to_vec(),
            unique: false,
            global: false,
            multi_valued: false,
            vector: false,
        }),
        is_single_scan: true,
        ..AccessPath::default()
    }
}

#[test]
fn duplicate_expression_index_ordering_records_the_actual_hidden_column() {
    let data_source = DataSource {
        generated_column_expressions: [
            (7, "lower(s)".into()),
            (17, "lower(s)".into()),
            (27, "lower(s)".into()),
        ]
        .into_iter()
        .collect(),
        partitioned: true,
        ..DataSource::default()
    };
    let property = PhysicalProperty {
        task_type: TaskType::CopMultiRead,
        sort_items: vec![SortItem {
            column: 7,
            desc: false,
        }],
        ..PhysicalProperty::default()
    };
    let mut path = duplicate_expression_index(&[17], &[None]);
    path.is_single_scan = false;
    let candidate = crate::find_best_task::getIndexCandidate(&data_source, &path, &property);

    assert_eq!(
        candidate.matchPropResult,
        crate::find_best_task::PropMatchResult::Matched
    );
    assert_eq!(candidate.matchedSortCols, vec![17]);
    let task = crate::find_best_task::convertToIndexScan(&data_source, &property, &candidate);
    let Task::Cop {
        index_plan: Some(index_scan),
        ..
    } = task
    else {
        panic!("expected an index lookup cop task")
    };
    assert_eq!(index_scan.by_items[0].column, Some(17));
}

#[test]
fn expression_index_merge_sort_preserves_nullability_and_branch_columns() {
    let expressions: std::collections::HashMap<usize, String> = [
        (7, "lower(s)".into()),
        (17, "lower(s)".into()),
        (27, "lower(s)".into()),
    ]
    .into_iter()
    .collect();
    let property = PhysicalProperty {
        sort_items: vec![SortItem {
            column: 7,
            desc: false,
        }],
        ..PhysicalProperty::default()
    };
    let nullable_source = DataSource {
        generated_column_expressions: expressions.clone(),
        not_null_columns: [17].into_iter().collect(),
        ..DataSource::default()
    };
    let mismatch = crate::find_best_task::getIndexCandidate(
        &nullable_source,
        &duplicate_expression_index(&[17], &[None]),
        &property,
    );
    assert_eq!(
        mismatch.matchPropResult,
        crate::find_best_task::PropMatchResult::NotMatched
    );

    let data_source = DataSource {
        generated_column_expressions: expressions,
        ..DataSource::default()
    };
    let mut left = duplicate_expression_index(&[1, 17], &[None, None]);
    left.access_conditions.push(Expression {
        name: "eq".into(),
        column: Some(1),
        ..Expression::default()
    });
    let mut right = duplicate_expression_index(&[2, 27], &[None, None]);
    right.access_conditions.push(Expression {
        name: "eq".into(),
        column: Some(2),
        ..Expression::default()
    });
    let merge_path = AccessPath {
        partial_index_paths: vec![left, right],
        ..AccessPath::default()
    };
    let candidate =
        crate::find_best_task::getIndexMergeCandidate(&data_source, &merge_path, &property);
    assert_eq!(
        candidate.matchPropResult,
        crate::find_best_task::PropMatchResult::Matched
    );
    assert_eq!(
        candidate.partialPathMatchResults[0].matchedSortCols,
        vec![17]
    );
    assert_eq!(
        candidate.partialPathMatchResults[1].matchedSortCols,
        vec![27]
    );
    let merge = convertToIndexMergeScan(&data_source, &property, &candidate);
    let reader = root_plan(&merge);
    assert_eq!(reader.children[0].by_items[0].column, Some(17));
    assert_eq!(reader.children[1].by_items[0].column, Some(27));

    let mut prefix = duplicate_expression_index(&[17, 27], &[Some(1), None]);
    prefix.const_cols = vec![true, false];
    let candidate = crate::find_best_task::getIndexCandidate(&data_source, &prefix, &property);
    assert_eq!(
        candidate.matchPropResult,
        crate::find_best_task::PropMatchResult::Matched
    );
    assert_eq!(candidate.matchedSortCols, vec![27]);
}

#[test]
fn TestTiFlashExtraColumnPruneCommitTS() {
    use crate::find_best_task::*;
    let ts = model_dependency::ExtraCommitTSID as usize;
    let ds = DataSource {
        columns: vec![ts],
        ..Default::default()
    };
    let prop = PhysicalProperty::default();
    let mut path = AccessPath {
        is_int_handle: true,
        ..Default::default()
    };
    for store in [StoreType::TiKv, StoreType::TiFlash] {
        path.store = Some(store);
        let task = convertToTableScan(&ds, &prop, &getTableCandidate(&ds, &path, &prop));
        assert_eq!(root_plan(&task).kind, PlanKind::TableScan);
        assert_eq!(root_plan(&task).store, store);
    }
    path.table_filters.push(Expression {
        name: "_tidb_commit_ts > 0".into(),
        column: Some(ts),
        ..Default::default()
    });
    let cop = PhysicalProperty {
        task_type: TaskType::CopSingleRead,
        ..Default::default()
    };
    let task = convertToTableScan(&ds, &cop, &getTableCandidate(&ds, &path, &cop));
    let Task::Cop {
        table_plan: Some(filter),
        store: StoreType::TiFlash,
        ..
    } = task
    else {
        panic!("expected TiFlash cop task");
    };
    assert_eq!(filter.kind, PlanKind::Selection);
    assert_eq!(filter.conditions[0].column, Some(ts));
    assert_eq!(filter.children[0].store, StoreType::TiFlash);
    path.table_filters.clear();
    path.store = Some(StoreType::TiKv);
    for id in [1, 2] {
        path.ranges.push(Range {
            low: vec![Datum::Int(id)],
            high: vec![Datum::Int(id)],
            ..Default::default()
        });
        assert!(isPointGetPath(&DataSource::default(), &path));
        assert!(!isPointGetPath(&ds, &path));
        let mut input = ds.clone();
        input.paths.push(path.clone());
        let task = findBestTask4LogicalDataSource(&input, &prop, 1);
        assert_eq!(root_plan(&task).kind, PlanKind::TableScan);
        assert_eq!(root_plan(&task).ranges, path.ranges.len());
    }
    path.is_int_handle = false;
    path.index = Some(IndexInfo {
        columns: vec![2],
        prefix_lengths: vec![None],
        unique: false,
        global: false,
        multi_valued: false,
        vector: false,
    });
    path.is_single_scan = true;
    assert!(convertToIndexScan(&ds, &prop, &getIndexCandidate(&ds, &path, &prop)).is_invalid());
    path.is_single_scan = false;
    let lookup = PhysicalProperty {
        task_type: TaskType::CopMultiRead,
        ..Default::default()
    };
    assert!(matches!(
        convertToIndexScan(&ds, &lookup, &getIndexCandidate(&ds, &path, &lookup)),
        Task::Cop {
            index_plan: Some(_),
            table_plan: Some(_),
            ..
        }
    ));
    let merge = AccessPath {
        partial_index_paths: vec![path.clone(), path],
        ..Default::default()
    };
    assert!(
        convertToIndexMergeScan(&ds, &prop, &getIndexMergeCandidate(&ds, &merge, &prop))
            .is_invalid()
    );
}
