// Copyright 2026 AsterSQL.
// Copyright 2021 PingCAP, Inc.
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

// AccessPath 相关工具函数的单元测试。
//
// 覆盖列长度映射比较（`CompareCol2Len`）以及访问路径是否仅含点查范围
// （`OnlyPointRange`）。AccessPath 是优化器为表/索引选择的一种访问路径；
// 点查范围（point range）指 LowVal 与 HighVal 相等的单点谓词。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use super::{
    AccessPath, Col2Len, CompareCol2Len, IndexLookUpPushDownByHint, IndexLookUpPushDownNone,
};
use expression::{mysql, types};

struct PathPlanContext {
    plan_id: AtomicI32,
    session: planctx::variable::SessionVars,
    expression: Arc<exprstatic::ExprContext>,
    build_pb: plan_base::BuildPBContext,
    builtin_function_usage: plan_base::BuiltinFunctionUsageCounter,
}

impl PathPlanContext {
    fn new() -> Self {
        let expression = Arc::new(exprstatic::NewExprContext(Vec::new()));
        let expression_for_build: Arc<dyn planctx::exprctx::BuildContext> = expression.clone();
        Self {
            plan_id: AtomicI32::new(0),
            session: planctx::variable::SessionVars::default(),
            expression,
            build_pb: plan_base::BuildPBContext {
                ExprCtx: expression_for_build,
                Client: None,
                TiFlashFastScan: false,
                TiFlashFineGrainedShuffleBatchSize: 0,
                GroupConcatMaxLen: 0,
                InExplainStmt: false,
                WarnHandler: None,
                ExtraWarnghandler: None,
            },
            builtin_function_usage: plan_base::BuiltinFunctionUsageCounter::default(),
        }
    }
}

impl plan_base::PlanContext for PathPlanContext {
    fn alloc_plan_id(&self) -> i32 {
        self.plan_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn ignore_explain_id_suffix(&self) -> bool {
        false
    }

    fn GetSessionVars(&self) -> &planctx::variable::SessionVars {
        &self.session
    }

    fn GetExprCtx(&self) -> &dyn planctx::exprctx::ExprContext {
        self.expression.as_ref()
    }

    fn GetRangerCtx(&self) -> &planctx::rangerctx::RangerContext<'_> {
        panic!("path test does not build ranges")
    }

    fn GetNullRejectCheckExprCtx(&self) -> &dyn planctx::exprctx::ExprContext {
        self.expression.as_ref()
    }

    fn GetBuildPBCtx(&self) -> &plan_base::BuildPBContext {
        &self.build_pb
    }

    fn BuiltinFunctionUsageInc(&self, scalar_func_sig_name: &str) {
        self.builtin_function_usage.Inc(scalar_func_sig_name)
    }
}

fn comparison_with(
    context: &PathPlanContext,
    name: &str,
    column: &expression::Column,
    other: expression::ExprBox,
) -> expression::ExprBox {
    expression::NewFunctionBase(
        context.expression.as_ref(),
        name,
        *types::NewFieldType(mysql::TypeTiny),
        vec![Box::new(column.clone()), other],
    )
    .unwrap_or_else(|error| panic!("{name} must be constructible: {error}"))
}

/// 验证 `CompareCol2Len`：比较两份列 ID→前缀长度映射的优劣与可比性。
/// Col2Len 中 `-1` 表示整列（无前缀限制）；不可比时仍返回偏序结果。
#[test]
fn test_compare_col2_len() {
    crate::main_test::setup_for_planner_util_test();
    /// 单组左右映射、期望比较结果与是否可比。
    struct Case {
        left: Col2Len,
        right: Col2Len,
        result: i32,
        comparable: bool,
    }
    // 由 (列 ID, 前缀长度) 列表构造 HashMap。
    let map = |entries: &[(i64, isize)]| HashMap::from_iter(entries.iter().copied());
    let cases = vec![
        // left 列更多且均为整列，优于 right。
        Case {
            left: map(&[(1, -1), (2, -1), (3, -1)]),
            right: map(&[(1, -1), (2, 10)]),
            result: 1,
            comparable: true,
        },
        // left 前缀更短，劣于 right。
        Case {
            left: map(&[(1, 5)]),
            right: map(&[(1, 10), (2, -1)]),
            result: -1,
            comparable: true,
        },
        // 列集合不一致，不可比。
        Case {
            left: map(&[(1, -1), (2, -1)]),
            right: map(&[(1, -1), (2, 5), (3, -1)]),
            result: -1,
            comparable: false,
        },
        Case {
            left: map(&[(1, -1), (2, 10)]),
            right: map(&[(1, -1), (2, 5), (3, -1)]),
            result: -1,
            comparable: false,
        },
        // 完全相同，相等且可比。
        Case {
            left: map(&[(1, -1), (2, 10)]),
            right: map(&[(1, -1), (2, 10)]),
            result: 0,
            comparable: true,
        },
        // 列集合相同但长度语义不同导致不可比。
        Case {
            left: map(&[(1, -1), (2, -1)]),
            right: map(&[(1, -1), (2, 10)]),
            result: -1,
            comparable: false,
        },
    ];

    for case in cases {
        assert_eq!(
            CompareCol2Len(&case.left, &case.right),
            (case.result, case.comparable)
        );
    }
}

/// Go 2f3a066 adds the MV access flag and exactly-covered predicates to the
/// `AccessPath.Clone` struct literal; unrelated omitted fields keep zero values.
#[test]
fn test_access_path_commit_2f3a066() {
    crate::main_test::setup_for_planner_util_test();
    let covered: expression::ExprBox = Box::new(expression::Column::new(
        *types::NewFieldType(mysql::TypeLonglong),
        7,
        7,
        0,
    ));
    let original = AccessPath {
        IndexMergeAccessMVIndex: true,
        IndexMergeMVCoveredConds: vec![covered],
        IndexLookUpPushDownBy: IndexLookUpPushDownByHint,
        ..Default::default()
    };

    let cloned = original.Clone();

    assert!(cloned.IndexMergeAccessMVIndex);
    assert_eq!(cloned.IndexMergeMVCoveredConds.len(), 1);
    assert!(!std::ptr::eq(
        original.IndexMergeMVCoveredConds[0].as_ref(),
        cloned.IndexMergeMVCoveredConds[0].as_ref(),
    ));
    assert_eq!(cloned.IndexLookUpPushDownBy, IndexLookUpPushDownNone);
}

/// 构造单列点查 Range：LowVal/HighVal 均为同一 Datum。
fn point(value: expression::types::Datum) -> ranger::Range {
    ranger::Range {
        LowVal: vec![value.clone()],
        HighVal: vec![value],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Default::default()
    }
}

/// 验证 `OnlyPointRange`：整型句柄与单列索引在仅点查时可返回 true，
/// 区间范围、NULL 点（非句柄）、多列索引则返回 false。
#[test]
fn test_only_point_range() {
    crate::main_test::setup_for_planner_util_test();
    // NULL Datum 也可用作点查边界（整型句柄路径允许）。
    let mut null = types::MinNotNullDatum();
    null.SetNull();
    let null_point = point(null);
    let one_point = point(types::NewIntDatum(1));
    // 区间 [1, 2]，非点查。
    let one_to_two = ranger::Range {
        LowVal: vec![types::NewIntDatum(1)],
        HighVal: vec![types::NewIntDatum(2)],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Default::default()
    };
    let type_context = (*types::DefaultStmtNoWarningContext).clone();

    // 整型句柄路径：仅点查为 true，混入区间后为 false。
    let mut int_handle = AccessPath {
        IsIntHandlePath: true,
        Ranges: vec![null_point.clone(), one_point.clone()],
        ..Default::default()
    };
    assert!(int_handle.OnlyPointRange(type_context.clone()));
    int_handle.Ranges = vec![one_point.clone(), one_to_two.clone()];
    assert!(!int_handle.OnlyPointRange(type_context.clone()));

    // 单列索引：单点为 true；含 NULL 或区间为 false。
    let mut index = AccessPath {
        Index: Some(model::IndexInfo {
            Columns: vec![model::IndexColumn::default()],
            ..Default::default()
        }),
        Ranges: vec![one_point.clone()],
        ..Default::default()
    };
    assert!(index.OnlyPointRange(type_context.clone()));
    index.Ranges = vec![null_point, one_point.clone()];
    assert!(!index.OnlyPointRange(type_context.clone()));
    index.Ranges = vec![one_point.clone(), one_to_two];
    assert!(!index.OnlyPointRange(type_context.clone()));

    // 多列索引即使只有一个点查 Range 也不视为 OnlyPointRange。
    index.Index.as_mut().unwrap().Columns =
        vec![model::IndexColumn::default(), model::IndexColumn::default()];
    index.Ranges = vec![one_point];
    assert!(!index.OnlyPointRange(type_context));
}

/// Go 2a6eaa1: once a correlated TIMESTAMP equality appears in an index
/// suffix, that predicate and later suffix predicates must remain as filters
/// because runtime range rebuilding may reject the timestamp endpoint.
#[test]
fn test_split_cor_col_access_cond_from_filters_commit_2a6eaa1() {
    crate::main_test::setup_for_planner_util_test();
    let context = PathPlanContext::new();
    let integer_type = *types::NewFieldType(mysql::TypeLonglong);
    let timestamp_type = *types::NewFieldType(mysql::TypeTimestamp);
    let key = expression::Column::new(integer_type.clone(), 1, 1, 0);
    let timestamp = expression::Column::new(timestamp_type.clone(), 2, 2, 1);
    let suffix = expression::Column::new(integer_type.clone(), 3, 3, 2);
    let correlated_timestamp: expression::ExprBox = Box::new(expression::CorrelatedColumn {
        column: expression::Column::new(timestamp_type, 20, 20, 0),
        data: None,
    });
    let timestamp_equality =
        comparison_with(&context, parser_ast::EQ, &timestamp, correlated_timestamp);
    let suffix_equality = comparison_with(
        &context,
        parser_ast::EQ,
        &suffix,
        Box::new(expression::Constant::with_type(
            types::NewIntDatum(1),
            integer_type,
        )),
    );
    let mut path = AccessPath {
        IdxCols: vec![key, timestamp, suffix],
        IdxColLens: vec![-1; 3],
        TableFilters: vec![timestamp_equality, suffix_equality],
        ..Default::default()
    };

    let (access, remained) = path.SplitCorColAccessCondFromFilters(&context, 1);

    assert_eq!(access.len(), 2);
    assert_eq!(remained.len(), 2);
    assert_eq!(path.ConstCols, vec![false, true, true]);
}

#[test]
fn test_is_index_join_unapplicable_commit_b7806e8() {
    let mut path = AccessPath::default();
    assert!(!path.IsIndexJoinUnapplicable());
    path.Index = Some(model::IndexInfo::default());
    assert!(!path.IsIndexJoinUnapplicable());

    path.Index.as_mut().unwrap().ConditionExprString = "a is not null".to_owned();
    assert!(path.IsUndetermined());
    assert!(!path.IsIndexJoinUnapplicable());

    path.Index.as_mut().unwrap().MVIndex = true;
    assert!(path.IsIndexJoinUnapplicable());
    path.Index.as_mut().unwrap().ConditionExprString.clear();
    assert!(path.IsIndexJoinUnapplicable());
    path.IsCommonHandlePath = true;
    assert!(!path.IsIndexJoinUnapplicable());
}
