// Copyright 2026 AsterSQL.

use super::rule_join_elimination::OuterJoinEliminator;
use super::rule_join_reorder::{JoinEdge, JoinNode, JoinPlan};
use super::task::{Expression, JoinType};

fn leaf(id: usize, schema: Vec<usize>, unique_keys: Vec<Vec<usize>>) -> JoinPlan {
    JoinPlan {
        id,
        node: JoinNode::Leaf {
            name: format!("t{id}"),
            predicates: Vec::new(),
            unique_keys,
            correlated_columns: Vec::new(),
        },
        schema,
        row_count: 1.0,
    }
}

fn left_join(
    id: usize,
    left: JoinPlan,
    right: JoinPlan,
    left_key: usize,
    right_key: usize,
) -> JoinPlan {
    let mut schema = left.schema.clone();
    schema.extend_from_slice(&right.schema);
    JoinPlan {
        id,
        node: JoinNode::Join {
            join_type: JoinType::LeftOuter,
            left: Box::new(left),
            right: Box::new(right),
            equal_conditions: vec![JoinEdge::new(left_key, right_key, false)],
            other_conditions: Vec::new(),
            preferred_method: None,
        },
        schema,
        row_count: 1.0,
    }
}

#[test]
fn duplicate_agnostic_aggregate_cannot_drop_join_when_it_uses_inner_column() {
    let plan = left_join(
        3,
        leaf(1, vec![1], Vec::new()),
        leaf(2, vec![2], Vec::new()),
        1,
        2,
    );
    let (eliminated, changed) = OuterJoinEliminator
        .tryToEliminateOuterJoin(&plan, &[2], &[1])
        .unwrap();

    assert!(!changed);
    assert!(eliminated.is_none());
}

#[test]
fn optimization_eliminates_consecutive_outer_joins() {
    let inner_join = left_join(
        4,
        leaf(1, vec![1], Vec::new()),
        leaf(2, vec![2], vec![vec![2]]),
        1,
        2,
    );
    let plan = left_join(5, inner_join, leaf(3, vec![3], vec![vec![3]]), 1, 3);

    let (optimized, changed) = OuterJoinEliminator.doOptimize(plan, &[], &[1]).unwrap();

    assert!(changed);
    assert!(matches!(optimized.node, JoinNode::Leaf { .. }));
    assert_eq!(optimized.id, 1);
}

#[test]
fn join_conditions_remain_required_while_optimizing_children() {
    let eliminable_child = left_join(
        4,
        leaf(1, vec![1], Vec::new()),
        leaf(2, vec![2], vec![vec![2]]),
        1,
        2,
    );
    let plan = JoinPlan {
        id: 6,
        schema: vec![1, 3],
        row_count: 1.0,
        node: JoinNode::Join {
            join_type: JoinType::Inner,
            left: Box::new(eliminable_child),
            right: Box::new(leaf(3, vec![3], Vec::new())),
            equal_conditions: vec![JoinEdge::new(2, 3, false)],
            other_conditions: vec![Expression {
                name: "predicate".into(),
                column: Some(2),
                ..Expression::default()
            }],
            preferred_method: None,
        },
    };

    let (optimized, _) = OuterJoinEliminator.doOptimize(plan, &[], &[]).unwrap();
    let JoinNode::Join { left, .. } = optimized.node else {
        panic!("root inner join must remain")
    };
    assert!(matches!(left.node, JoinNode::Join { .. }));
}

#[test]
fn rule_name_matches_go_registration_name() {
    assert_eq!(OuterJoinEliminator.Name(), "outer_join_eliminate");
}

#[test]
fn test_extract_inner_join_keys_commit_d8f5736() {
    use expression_dependency::{Column, NewFunctionBase, ScalarFunction, ast, mysql, types};

    let column = |id, collation: &str| {
        let mut tp = types::NewFieldType(mysql::TypeVarchar);
        tp.SetCharset("utf8mb4".into());
        tp.SetCollate(collation.into());
        Box::new(Column::new(*tp, id, id, 0))
    };
    for op in [ast::EQ, ast::NullEQ] {
        let mut eq = NewFunctionBase(
            &exprstatic_dependency::NewExprContext(vec![]),
            op,
            *types::NewFieldType(mysql::TypeTiny),
            vec![column(1, "utf8mb4_general_ci"), column(2, "utf8mb4_bin")],
        )
        .unwrap();
        let eq = eq.as_any_mut().downcast_mut::<ScalarFunction>().unwrap();
        eq.SetCharsetAndCollation(("utf8mb4".into(), "utf8mb4_general_ci".into()));
        let edge = JoinEdge::from_equality(eq).unwrap();
        let edges = std::slice::from_ref(&edge);
        let (keys, nulls) = OuterJoinEliminator.extractInnerJoinKeys(edges, 0);
        assert!(keys.contains(&1));
        assert_eq!(nulls.contains(&1), op == ast::NullEQ);
        let (keys, nulls) = OuterJoinEliminator.extractInnerJoinKeys(edges, 1);
        assert!(keys.is_empty() && nulls.is_empty());

        let mut plan = left_join(
            3,
            leaf(1, vec![1], vec![]),
            leaf(2, vec![2], vec![vec![2]]),
            1,
            2,
        );
        let JoinNode::Join {
            equal_conditions, ..
        } = &mut plan.node
        else {
            unreachable!()
        };
        equal_conditions[0] = edge;
        let (replacement, changed) = OuterJoinEliminator
            .tryToEliminateOuterJoin(&plan, &[], &[1])
            .unwrap();
        assert!(!changed && replacement.is_none());
    }
}
