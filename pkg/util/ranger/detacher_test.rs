// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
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

use crate::test_support_aster_unit_test::{
    column, comparison, disjunction, equality, field_type, ranger_context, scalar,
};
use crate::{DetachCondAndBuildRangeForIndex, ast, charset, mysql, types};

fn conjunction(
    context: &rangerctx::RangerContext<'_>,
    conditions: Vec<expression::ExprBox>,
) -> expression::ExprBox {
    let mut conditions = conditions.into_iter();
    let first = conditions.next().expect("CNF requires at least one item");
    conditions.fold(first, |left, right| {
        scalar(context, ast::LogicAnd, vec![left, right])
    })
}

fn string_column() -> expression::Column {
    let mut field_type = field_type(mysql::TypeVarchar);
    field_type.SetFlen(20);
    field_type.SetCharset(charset::CharsetBin.to_owned());
    field_type.SetCollate(charset::CollationBin.to_owned());
    expression::Column::new(field_type, 2, 2, 1)
}

fn string_comparison(
    context: &rangerctx::RangerContext<'_>,
    name: &str,
    indexed: &expression::Column,
    value: &str,
) -> expression::ExprBox {
    scalar(
        context,
        name,
        vec![
            Box::new(indexed.clone()),
            Box::new(expression::Constant::with_type(
                types::NewCollationStringDatum(value.to_owned(), charset::CollationBin.to_owned()),
                indexed.RetType.clone().expect("string column has a type"),
            )),
        ],
    )
}

// Go 379c5c45e37 / issue73063: replacing the first-column range with a more
// selective DNF range must retain the prefix-index comparison as a filter.
#[test]
fn test_detachcnf_cond_and_build_range_for_index_commit_379c5c4() {
    let context = ranger_context();
    let a = column(1, 0);
    let b = string_column();
    let c = column(3, 2);
    let prefix_branch = conjunction(
        &context,
        vec![
            equality(&context, &a, 1),
            string_comparison(&context, ast::GT, &b, "xx"),
        ],
    );
    let index_predicate = disjunction(
        &context,
        vec![prefix_branch, comparison(&context, ast::GT, &a, 2)],
    );
    let table_filter = equality(&context, &c, 1);

    let result = DetachCondAndBuildRangeForIndex(
        &context,
        vec![index_predicate.clone(), table_filter.clone()],
        vec![a, b],
        vec![types::UnspecifiedLength, 1],
        0,
    )
    .expect("prefix-index DNF range detachment succeeds");

    let eval_context = context.ExprCtx.GetEvalCtx();
    assert!(
        result
            .RemainedConds
            .iter()
            .any(|condition| condition.Equal(eval_context, index_predicate.as_ref())),
        "the approximate prefix-index DNF must remain a filter"
    );
    assert!(
        result
            .RemainedConds
            .iter()
            .any(|condition| condition.Equal(eval_context, table_filter.as_ref())),
        "the non-indexed table predicate must remain a filter"
    );
}
