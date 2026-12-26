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

use crate::{BuildContext, Constant, ExprBox, NewFunctionBase, chunk, mysql, types};

fn arg(value: types::Datum, tp: u8) -> ExprBox {
    Box::new(Constant::with_type(value, *types::NewFieldType(tp)))
}

fn text(value: &str) -> ExprBox {
    arg(types::NewStringDatum(value.into()), mysql::TypeVarString)
}

fn int(value: i64) -> ExprBox {
    arg(types::NewIntDatum(value), mysql::TypeLonglong)
}

#[test]
fn masking_builtin_types_and_nulls() {
    let ctx = exprstatic::NewExprContext(vec![]);
    let eval = ctx.GetEvalCtx();
    let build = |name: &str, args| {
        NewFunctionBase(
            &ctx,
            name,
            *types::NewFieldType(mysql::TypeUnspecified),
            args,
        )
    };
    let row = chunk::Row::default();
    assert!(build("mask_full", vec![int(7)]).is_err());
    assert!(build("mask_partial", vec![int(7), int(1), int(1), text("*")]).is_err());
    assert!(build("mask_date", vec![text("2020-01-01"), text("Y-M-D")]).is_err());
    assert!(
        build("mask_null", vec![int(7)])
            .unwrap()
            .Eval(eval, row.clone())
            .unwrap()
            .IsNull()
    );
    assert!(
        build(
            "mask_full",
            vec![arg(types::Datum::default(), mysql::TypeVarString)]
        )
        .unwrap()
        .Eval(eval, row.clone())
        .unwrap()
        .IsNull()
    );
    assert_eq!(
        build("mask_full", vec![text("张a三")])
            .unwrap()
            .EvalString(eval, row.clone())
            .unwrap(),
        ("XXX".into(), false)
    );
    assert_eq!(
        build(
            "mask_full",
            vec![arg(types::NewIntDatum(2026), mysql::TypeYear)]
        )
        .unwrap()
        .EvalInt(eval, row.clone())
        .unwrap(),
        (0, false)
    );
    assert_eq!(
        build(
            "mask_full",
            vec![arg(types::NewFloat64Datum(1.5), mysql::TypeDouble)]
        )
        .unwrap()
        .EvalReal(eval, row)
        .unwrap(),
        (0.0, false)
    );
}

#[test]
fn masking_partial_binary_utf8_and_bounds() {
    let ctx = exprstatic::NewExprContext(vec![]);
    let eval = ctx.GetEvalCtx();
    let run = |source, left, right, pad| {
        NewFunctionBase(
            &ctx,
            "mask_partial",
            *types::NewFieldType(mysql::TypeUnspecified),
            vec![source, int(left), int(right), pad],
        )
        .unwrap()
        .Eval(eval, chunk::Row::default())
    };
    assert_eq!(
        run(text("abcdef"), 1, 2, text("*")).unwrap().GetString(),
        "a***ef"
    );
    assert_eq!(
        run(text("中文甲"), 1, 1, text("星")).unwrap().GetString(),
        "中星甲"
    );
    assert_eq!(
        run(text("abc"), i64::MAX, i64::MAX - 1, text("x"))
            .unwrap()
            .GetString(),
        "abc"
    );
    assert!(run(text("abc"), -1, 0, text("*")).is_err());
    assert!(run(text("abc"), 0, 0, text("ab")).is_err());
    let binary = |bytes: &[u8]| {
        let mut tp = *types::NewFieldType(mysql::TypeVarString);
        types_dependency::field::SetBinChsClnFlag(&mut tp);
        Box::new(Constant::with_type(
            types::NewBytesDatum(bytes.to_vec()),
            tp,
        )) as ExprBox
    };
    assert_eq!(
        run(text("中文甲"), 1, 1, binary(b"*")).unwrap().GetString(),
        "中*甲"
    );
    assert_eq!(
        run(binary(&[0xff, 1, 2, 0xfe]), 1, 1, text("*"))
            .unwrap()
            .GetBytes(),
        vec![0xff, 42, 42, 0xfe]
    );
    assert!(run(binary(b"abc"), 0, 0, text("星")).is_err());
}

#[test]
fn masking_date_templates_validate_calendar_and_clear_time() {
    let ctx = exprstatic::NewExprContext(vec![]);
    let eval = ctx.GetEvalCtx();
    let run = |template: Option<&str>| {
        use types_dependency::time::{FromDate, NewTime};
        let t = NewTime(FromDate(2024, 2, 29, 12, 13, 14, 0), mysql::TypeDatetime, 0);
        let mut args = vec![arg(types::NewTimeDatum(t), mysql::TypeDatetime)];
        if let Some(s) = template {
            args.push(text(s));
        }
        NewFunctionBase(
            &ctx,
            if template.is_some() {
                "mask_date"
            } else {
                "mask_full"
            },
            *types::NewFieldType(mysql::TypeUnspecified),
            args,
        )
        .unwrap()
        .EvalTime(eval, chunk::Row::default())
    };
    assert_eq!(run(None).unwrap().0.to_string(), "1970-01-01 00:00:00");
    assert_eq!(
        run(Some("Y-01-01")).unwrap().0.to_string(),
        "2024-01-01 00:00:00"
    );
    for template in [
        "2023-M-D", "Y-13-D", "Y-M-30", "Y--D", "y-M-D", "Y-M", "Y-M-+1",
    ] {
        assert!(run(Some(template)).is_err(), "{template}");
    }
}
