// Copyright 2026 AsterSQL.

use crate::*;

fn column(id: i64, field_type: expression::types::FieldType) -> Column {
    let mut column = Column::default();
    column.UniqueID = id;
    column.RetType = Some(field_type);
    column
}

#[test]
fn redundant_column_resolution_matches_go_guards() {
    let redundant = column(
        2,
        *expression::types::NewFieldType(expression::mysql::TypeLonglong),
    );
    let visible = column(
        1,
        *expression::types::NewFieldType(expression::mysql::TypeLonglong),
    );
    let mut join = LogicalJoin::default();
    join.SetSchema(expression::NewSchema(vec![visible.clone()]));
    join.SetOutputNames(NameSlice(vec![None]));
    join.RegisterRedundantColumnMapping(redundant.UniqueID, 0);

    join.JoinType = JoinType::LeftOuterJoin;
    assert!(join.ResolveRedundantColumn(&redundant).is_none());

    join.JoinType = JoinType::InnerJoin;
    assert_eq!(
        join.ResolveRedundantColumn(&redundant)
            .map(|column| column.UniqueID),
        Some(visible.UniqueID)
    );

    join.SetOutputNames(NameSlice(Vec::new()));
    assert!(join.ResolveRedundantColumn(&redundant).is_none());

    join.SetOutputNames(NameSlice(vec![None]));
    let mut incompatible = redundant.clone();
    incompatible
        .RetType
        .as_mut()
        .expect("field type")
        .SetFlag(expression::mysql::UnsignedFlag);
    assert!(join.ResolveRedundantColumn(&incompatible).is_none());
}

#[test]
fn test_build_key_info_commit_d8f5736() {
    use expression::{ast, mysql, types};

    let string_col = |id, collation: &str| {
        let mut tp = types::NewFieldType(mysql::TypeVarchar);
        tp.SetCharset("utf8mb4".into());
        tp.SetCollate(collation.into());
        column(id, *tp)
    };
    let ci = string_col(1, "utf8mb4_general_ci");
    let bin = string_col(2, "utf8mb4_bin");
    let child = |col: &Column| {
        let mut plan = LogicalSchemaProducer::default();
        plan.SetSchema(expression::NewSchema(vec![col.clone()]));
        plan.Schema_mut().PKOrUK = vec![vec![col.clone()]];
        Box::new(plan)
    };
    let mut eq = expression::NewFunctionBase(
        &exprstatic::NewExprContext(vec![]),
        ast::EQ,
        *types::NewFieldType(mysql::TypeTiny),
        vec![Box::new(ci.clone()), Box::new(bin.clone())],
    )
    .unwrap();
    eq.as_any_mut()
        .downcast_mut::<expression::ScalarFunction>()
        .unwrap()
        .SetCharsetAndCollation(("utf8mb4".into(), "utf8mb4_general_ci".into()));
    let mut join = LogicalJoin::default();
    join.EqualConditions.push(eq);
    for (left, right, kind, expected) in [
        (&ci, &bin, JoinType::InnerJoin, vec![2]),
        (&bin, &ci, JoinType::InnerJoin, vec![2]),
        (&ci, &bin, JoinType::LeftOuterJoin, vec![]),
        (&bin, &ci, JoinType::RightOuterJoin, vec![]),
        (&bin, &ci, JoinType::LeftOuterJoin, vec![2]),
        (&ci, &bin, JoinType::RightOuterJoin, vec![2]),
    ] {
        join.JoinType = kind;
        join.SetChildren(vec![child(left), child(right)]);
        join.SetSchema(expression::NewSchema(vec![left.clone(), right.clone()]));
        join.BuildKeyInfo();
        let keys: Vec<_> = join
            .Schema()
            .PKOrUK
            .iter()
            .map(|key| key[0].UniqueID)
            .collect();
        assert_eq!(keys, expected);
        let (l, r) = join.GetJoinKeys();
        assert_eq!(
            (l[0].UniqueID, r[0].UniqueID),
            (left.UniqueID, right.UniqueID)
        );
    }
}
