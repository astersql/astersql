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

use crate::*;

fn int_column(unique_id: i64) -> Column {
    Column::new(
        *types::NewFieldType(mysql::TypeLonglong),
        unique_id,
        unique_id,
        unique_id as isize,
    )
}

fn binary(
    ctx: &dyn BuildContext,
    name: &str,
    left: Box<dyn Expression>,
    right: Box<dyn Expression>,
) -> Box<dyn Expression> {
    NewFunctionInternal(
        ctx,
        name,
        *types::NewFieldType(mysql::TypeLonglong),
        vec![left, right],
    )
    .expect("the test expression must be constructible")
}

#[test]
fn borrowed_join_propagation_matches_owned_context_and_preserves_join_key() {
    let ctx = exprstatic::NewExprContext(Vec::new());
    let left = int_column(1);
    let right = int_column(2);
    let conditions = vec![
        binary(
            &ctx,
            ast::EQ,
            Box::new(left.clone()),
            Box::new(right.clone()),
        ),
        binary(
            &ctx,
            ast::EQ,
            Box::new(left.clone()),
            Box::new(Constant::with_type(
                types::NewIntDatum(1),
                *types::NewFieldType(mysql::TypeLonglong),
            )),
        ),
    ];
    let render = |items: Vec<Box<dyn Expression>>| {
        items
            .iter()
            .map(|item| item.StringWithCtx(None, errors::RedactLogDisable))
            .collect::<Vec<_>>()
    };
    for keep in [false, true] {
        let borrowed = PropagateConstantForJoinRef(
            &ctx,
            keep,
            NewSchema(vec![left.clone()]),
            NewSchema(vec![right.clone()]),
            None,
            conditions.clone(),
        );
        let owned = crate::constant_propagation_kernel::PropagateConstantForJoin(
            Box::new(exprstatic::NewExprContext(Vec::new())),
            keep,
            NewSchema(vec![left.clone()]),
            NewSchema(vec![right.clone()]),
            None,
            conditions.clone(),
        );
        let borrowed = render(borrowed);
        assert_eq!(borrowed, render(owned));
        if keep {
            assert!(borrowed.iter().any(|item| item == "eq(Column#1, Column#2)"));
        }
    }
}

#[test]
fn non_equality_column_comparison_does_not_create_an_equivalence_class() {
    let ctx = exprstatic::NewExprContext(Vec::new());
    let left = int_column(1);
    let right = int_column(2);
    let conditions = vec![
        binary(&ctx, ast::NE, Box::new(left.clone()), Box::new(right)),
        binary(
            &ctx,
            ast::GT,
            Box::new(left),
            Box::new(Constant::with_type(
                types::NewIntDatum(1),
                *types::NewFieldType(mysql::TypeLonglong),
            )),
        ),
    ];

    let propagated = PropagateConstantRef(&ctx, None, conditions);
    let rendered = propagated
        .iter()
        .map(|expr| expr.StringWithCtx(None, errors::RedactLogDisable))
        .collect::<Vec<_>>();

    assert_eq!(rendered, ["ne(Column#1, Column#2)", "gt(Column#1, 1)"]);
}

#[test]
fn test_try_to_replace_cond_commit_30bbec0() {
    let ctx = exprstatic::NewExprContext(Vec::new());
    for (charset, collation, propagates) in [
        (charset::CharsetUTF8MB4, "utf8mb4_general_ci", false),
        (charset::CharsetUTF8MB4, charset::CollationUTF8MB4, false),
        (charset::CharsetBin, charset::CollationBin, true),
        (
            charset::CharsetUTF8MB4,
            charset::CollationUTF8MB40900Bin,
            true,
        ),
    ] {
        let mut field_type = *types::NewFieldType(mysql::TypeVarchar);
        field_type.SetCharset(charset.to_owned());
        field_type.SetCollate(collation.to_owned());
        let left = Column::new(field_type.clone(), 1, 1, 0);
        let right = Column::new(field_type.clone(), 2, 2, 1);
        let equality = binary(
            &ctx,
            ast::EQ,
            Box::new(left.clone()),
            Box::new(right.clone()),
        );
        for operator in [ast::Like, ast::Ilike] {
            let pattern = |column: &Column| {
                NewFunctionInternal(
                    &ctx,
                    operator,
                    *types::NewFieldType(mysql::TypeLonglong),
                    vec![
                        Box::new(column.clone()),
                        Box::new(Constant::with_type(
                            types::NewStringDatum("a_".to_owned()),
                            field_type.clone(),
                        )),
                        Box::new(Constant::with_type(
                            types::NewIntDatum(i64::from(b'\\')),
                            *types::NewFieldType(mysql::TypeLonglong),
                        )),
                    ],
                )
                .expect("LIKE predicate must be constructible")
            };
            let source = pattern(&left);
            let derived = pattern(&right);
            let result = PropagateConstantRef(&ctx, None, vec![equality.clone(), source.clone()]);
            assert!(
                result
                    .iter()
                    .any(|item| item.Equal(ctx.GetEvalCtx(), source.as_ref()))
            );
            assert_eq!(
                result
                    .iter()
                    .any(|item| item.Equal(ctx.GetEvalCtx(), derived.as_ref())),
                propagates,
                "{operator} under {collation}",
            );
        }
    }
}

#[test]
fn outer_join_constant_evaluation_error_preserves_the_original_conditions() {
    let mut parameter = Constant::with_type(
        types::NewIntDatum(0),
        *types::NewFieldType(mysql::TypeLonglong),
    );
    parameter.ParamMarker = Some(ParamMarker::new(usize::MAX));

    let (join, filter) = crate::constant_propagation_kernel::PropConstForOuterJoin(
        Box::new(exprstatic::NewExprContext(Vec::new())),
        Vec::new(),
        vec![Box::new(parameter)],
        NewSchema(Vec::new()),
        NewSchema(Vec::new()),
        false,
        false,
        None,
    );

    assert!(join.is_empty());
    assert_eq!(filter.len(), 1);
    assert!(
        filter[0]
            .as_constant()
            .and_then(|constant| constant.ParamMarker.as_ref())
            .is_some()
    );
}

#[test]
fn test_prop_outer_join_const_solver_commit_a1d6054() {
    let ctx = exprstatic::NewExprContext(Vec::new());
    let outer = not_null_column(1);
    let inner = not_null_column(2);
    let outer_secondary = int_column(3);
    let inner_secondary = int_column(4);
    let bound = |column: &Column| {
        binary(
            &ctx,
            ast::LT,
            Box::new(column.clone()),
            Box::new(Constant::with_type(
                types::NewIntDatum(8),
                *types::NewFieldType(mysql::TypeLonglong),
            )),
        )
    };
    let render = |items: &[Box<dyn Expression>]| {
        items
            .iter()
            .map(|item| item.StringWithCtx(None, errors::RedactLogDisable))
            .collect::<Vec<_>>()
    };
    for (name, operator, outer_key, inner_key, from_in, propagates) in [
        ("non-null keys", ast::EQ, &outer, &inner, false, true),
        (
            "nullable outer input",
            ast::EQ,
            &int_column(1),
            &inner,
            false,
            false,
        ),
        (
            "nullable inner input",
            ast::EQ,
            &outer,
            &int_column(2),
            false,
            false,
        ),
        ("IN operand", ast::EQ, &outer, &inner, true, false),
        (
            "NULL-safe equality",
            ast::NullEQ,
            &outer,
            &inner,
            false,
            false,
        ),
    ] {
        // The join expression retains NOT NULL even when the child schema is
        // null-extended. The secondary key is nullable in both representations.
        let mut inner_operand = inner.clone();
        inner_operand.InOperand = from_in;
        let equality = binary(
            &ctx,
            operator,
            Box::new(inner_operand),
            Box::new(outer.clone()),
        );
        let nullable_equality = binary(
            &ctx,
            ast::EQ,
            Box::new(outer_secondary.clone()),
            Box::new(inner_secondary.clone()),
        );
        let filters = vec![bound(&outer), bound(&outer_secondary)];
        let (join, filter) = crate::constant_propagation_kernel::PropConstForOuterJoin(
            Box::new(exprstatic::NewExprContext(Vec::new())),
            vec![equality.clone(), nullable_equality.clone()],
            filters.clone(),
            NewSchema(vec![outer_key.clone(), outer_secondary.clone()]),
            NewSchema(vec![inner_key.clone(), inner_secondary.clone()]),
            false,
            true,
            None,
        );
        let mut expected = vec![equality, nullable_equality];
        if propagates {
            expected.push(bound(&inner));
        }
        assert_eq!(render(&join), render(&expected), "{name}");
        assert_eq!(render(&filter), render(&filters), "{name}");
    }
}

fn not_null_column(id: i64) -> Column {
    let mut column = int_column(id);
    column.RetType.as_mut().unwrap().AddFlag(mysql::NotNullFlag);
    column
}

#[test]
fn test_prop_outer_join_const_solver_commit_a1d6054_anti_semi() {
    let ctx = exprstatic::NewExprContext(Vec::new());
    let outer = not_null_column(1);
    let inner = not_null_column(2);
    let other_outer = not_null_column(3);
    let bound = |key: &Column| {
        binary(
            &ctx,
            ast::LT,
            Box::new(key.clone()),
            Box::new(Constant::with_type(
                types::NewIntDatum(1),
                *types::NewFieldType(mysql::TypeLonglong),
            )),
        )
    };
    let equality = |left: &Column, right: &Column| {
        binary(
            &ctx,
            ast::EQ,
            Box::new(left.clone()),
            Box::new(right.clone()),
        )
    };
    // The MPP fixture needs a range on the inner key from an outer-only ON
    // condition. TPC-H Q21 also gets a second equality from the outer filter.
    let (join, filter) = crate::constant_propagation_kernel::PropConstForOuterJoin(
        Box::new(exprstatic::NewExprContext(Vec::new())),
        vec![equality(&outer, &inner), bound(&outer)],
        vec![equality(&other_outer, &outer)],
        NewSchema(vec![outer.clone(), other_outer.clone()]),
        NewSchema(vec![inner.clone()]),
        false,
        true,
        None,
    );
    for expected in [bound(&outer), bound(&inner), equality(&other_outer, &inner)] {
        assert!(
            join.iter()
                .any(|condition| condition.Equal(ctx.GetEvalCtx(), expected.as_ref()))
        );
    }
    assert_eq!(filter.len(), 1);
    assert!(filter[0].Equal(ctx.GetEvalCtx(), equality(&other_outer, &outer).as_ref()));
}
