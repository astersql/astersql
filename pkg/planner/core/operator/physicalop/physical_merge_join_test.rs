// Copyright 2026 AsterSQL.

use std::collections::HashSet;

use expression::{Column, ExprBox};
use property::SortItem;

use crate::{
    find_max_prefix_len, is_sort_prop_compatible_with_join_keys, move_equal_to_other_conditions,
    reorder_by_offsets, try_to_get_child_req_prop,
};

fn column(id: i64) -> Column {
    Column::new(
        *expression::types::NewFieldType(expression::mysql::TypeLonglong),
        id,
        id,
        0,
    )
}

#[test]
fn max_prefix_uses_the_longest_candidate_like_go() {
    let keys = vec![column(1), column(2), column(3)];
    let candidates = vec![vec![column(1)], vec![column(1), column(2)], vec![column(2)]];
    assert_eq!(find_max_prefix_len(&candidates, &keys), 2);
}

#[test]
fn offset_reordering_keeps_unselected_values_in_original_order() {
    assert_eq!(
        reorder_by_offsets(&[10, 20, 30, 40], &[2, 0]),
        [30, 10, 20, 40]
    );
    assert_eq!(
        reorder_by_offsets(&[true, false, false], &[1]),
        [false, true, false]
    );
}

#[test]
fn unused_equal_conditions_are_appended_after_existing_other_conditions() {
    let other: Vec<ExprBox> = vec![Box::new(column(9))];
    let equal: Vec<ExprBox> = vec![
        Box::new(column(1)),
        Box::new(column(2)),
        Box::new(column(3)),
    ];
    let moved = move_equal_to_other_conditions(&other, &equal, &[1]);
    let ids = moved
        .iter()
        .map(|expression| expression.as_column().unwrap().UniqueID)
        .collect::<Vec<_>>();
    assert_eq!(ids, [9, 1, 3]);
}

#[test]
fn sort_property_may_skip_only_leading_constant_join_keys() {
    let keys = vec![column(1), column(2), column(3)];
    let sort_on_two = vec![SortItem {
        Col: column(2),
        Desc: false,
    }];
    assert!(is_sort_prop_compatible_with_join_keys(
        &sort_on_two,
        &keys,
        &HashSet::from([1]),
    ));
    let sort_on_three = vec![SortItem {
        Col: column(3),
        Desc: false,
    }];
    assert!(!is_sort_prop_compatible_with_join_keys(
        &sort_on_three,
        &keys,
        &HashSet::from([1]),
    ));
    assert!(is_sort_prop_compatible_with_join_keys(
        &sort_on_three,
        &keys,
        &HashSet::from([1, 2]),
    ));
}

#[test]
fn test_get_merge_join_commit_4cf8049() {
    use base::JoinType;
    use property::{NewPhysicalProperty, PhysicalProperty, RootTaskType};

    let left = [column(1), column(2)];
    let right = [column(3), column(4)];
    assert!(
        try_to_get_child_req_prop(
            JoinType::InnerJoin,
            &left,
            &right,
            &PhysicalProperty::default(),
            || panic!("a candidate with no required order must skip FD extraction"),
        )
        .is_some()
    );
    let mut prop = NewPhysicalProperty(RootTaskType, &[left[1].clone()], true, f64::MAX, false);
    prop.NoCopPushDown = true;
    let empty_constants = HashSet::new();
    assert!(
        try_to_get_child_req_prop(JoinType::InnerJoin, &left, &right, &prop, || {
            &empty_constants
        })
        .is_none()
    );
    let constants = HashSet::from([left[0].UniqueID]);
    let (desc, [left_prop, right_prop]) =
        try_to_get_child_req_prop(JoinType::InnerJoin, &left, &right, &prop, || &constants)
            .expect("the leading constant can be skipped for order matching");
    assert!(desc);
    for (child, keys) in [(left_prop, left), (right_prop, right)] {
        assert!(child.NoCopPushDown);
        assert_eq!(child.SortItems.len(), keys.len());
        assert!(
            child
                .SortItems
                .iter()
                .zip(keys)
                .all(|(item, key)| { item.Desc && item.Col.EqualColumn(&key) })
        );
    }
}

#[test]
fn test_get_merge_join_commit_8a7de76() {
    use base::JoinType;
    use expression::{NewFunction, NewSchema, mysql, types};
    use logicalop::{LogicalJoin, LogicalPlan, LogicalTableDual};
    use property::{NewPhysicalProperty, RootTaskType, StatsInfo};

    let expected = |kind, sorted: bool, ratio, limit| {
        let ctx = crate::physical_utils_test::context_with_ratio(ratio);
        let [left, right] = [column(1), column(2)];
        let child = |key: &Column, rows| {
            let mut dual = LogicalTableDual::default().Init(ctx.clone(), 0);
            dual.SetSchema(NewSchema(vec![key.clone()]));
            dual.SetStats(StatsInfo {
                RowCount: rows,
                ..Default::default()
            });
            Box::new(dual) as Box<dyn LogicalPlan>
        };
        let mut join = LogicalJoin::default().Init(ctx.clone(), 0);
        join.JoinType = kind;
        join.SetChildren(vec![child(&left, 200.0), child(&right, 3960.0)]);
        join.SetSchema(NewSchema(vec![left.clone()]));
        join.SetStats(StatsInfo {
            RowCount: 100.0,
            ..Default::default()
        });
        join.EqualConditions.push(
            NewFunction(
                ctx.GetExprCtx(),
                parser_ast::EQ,
                *types::NewFieldType(mysql::TypeTiny),
                vec![Box::new(left.clone()), Box::new(right.clone())],
            )
            .unwrap(),
        );
        join.LeftProperties = vec![vec![left.clone()]];
        join.RightProperties = vec![vec![right]];
        let order = if sorted { vec![left] } else { vec![] };
        let prop = NewPhysicalProperty(RootTaskType, &order, false, limit, false);
        let candidates = crate::GetMergeJoinCandidates(&mut join, &prop);
        assert_eq!(candidates.len(), 1);
        let plan = &candidates[0]
            .BasePhysicalJoin
            .PhysicalSchemaProducer
            .BasePhysicalPlan;
        [0, 1].map(|i| plan.GetChildReqProps(i).ExpectedCnt)
    };

    for kind in [JoinType::SemiJoin, JoinType::AntiSemiJoin] {
        for ratio in [-1.0_f64, 0.0, 0.5, 1.0] {
            let penalty = ratio.max(0.0);
            assert_eq!(
                expected(kind, false, ratio, 1.0),
                [2.0 + 100.0 * penalty, 39.6 + 3860.0 * penalty]
            );
        }
        assert_eq!(expected(kind, false, 0.5, 100.0), [f64::MAX; 2]);
    }
    for kind in [
        JoinType::InnerJoin,
        JoinType::LeftOuterSemiJoin,
        JoinType::AntiLeftOuterSemiJoin,
    ] {
        assert_eq!(expected(kind, false, 0.5, 1.0), [2.0, 39.6]);
    }
    assert_eq!(
        expected(JoinType::InnerJoin, true, 0.5, 1.0),
        [52.0, 1969.6]
    );
}
