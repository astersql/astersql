// Copyright 2026 AsterSQL.

// 表达式重写器与工厂安装的单元测试。
//
// 校验规划器表达式工厂（`InstallPlannerExpressionFactory`）可重复安装且幂等：
// 多次调用不会因重复注册而失败；同时覆盖多列 IN 子查询逐列生成连接条件。

use logicalop_dependency as logicalop;
use logicalop_dependency::LogicalPlan as _;

use super::main_test::{build_logical_for_test, logical_plan_string};

/// 深度优先查找第一个 Apply。
fn first_apply(plan: &dyn logicalop::LogicalPlan) -> Option<&logicalop::LogicalApply> {
    plan.as_any()
        .downcast_ref::<logicalop::LogicalApply>()
        .or_else(|| {
            plan.Children()
                .iter()
                .find_map(|child| first_apply(child.as_ref()))
        })
}

/// 验证表达式工厂安装是幂等的：连续两次安装均应成功。
#[test]
fn planner_factory_installation_is_idempotent() {
    crate::InstallPlannerExpressionFactory().unwrap();
    crate::InstallPlannerExpressionFactory().unwrap();
}

/// 来源提交 dfb1cb4001a：多列 IN 应按列构造条件，并保留 ROW 级 collation 判定。
#[test]
fn test_build_in_subquery_conditions_commit_dfb1cb4() {
    let sql = "SELECT * FROM t WHERE \
               (CAST(b AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_general_ci, a) IN \
               (SELECT CAST(b AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_general_ci, a \
                FROM t2)";
    let (_, plan) = build_logical_for_test(sql).unwrap_or_else(|error| panic!("{error}"));
    let plan_text = logical_plan_string(plan.as_ref());
    let apply = first_apply(plan.as_ref())
        .unwrap_or_else(|| panic!("multi-column IN must remain a SemiApply: {plan_text}"));

    let join = &apply.LogicalJoin;
    let conditions = join
        .EqualConditions
        .iter()
        .chain(&join.NAEQConditions)
        .chain(&join.LeftConditions)
        .chain(&join.RightConditions)
        .chain(&join.OtherConditions)
        .collect::<Vec<_>>();
    assert_eq!(
        conditions.len(),
        2,
        "one equality is required for each IN column: {plan_text}"
    );
    assert!(conditions.iter().all(|condition| {
        condition
            .as_scalar_function()
            .is_some_and(|function| function.FuncName.L == crate::ast::EQ)
    }));
}
