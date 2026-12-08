// Copyright 2026 AsterSQL.
// Copyright 2017 PingCAP, Inc.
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

// Range / Ranges 基础行为的单元测试。
//
// 覆盖：点范围判定与字符串展示、full range（含无符号 handle）、内存估算、
// 多列/单列区间交集（空集、子集、重叠）以及交集后粒度与 collator 数量保持。

use crate::test_support_aster_unit_test::{int_range, ranger_context};
use crate::{EmptyRangeSize, IntersectSortedRanges, Range, Ranges, UnionRanges, collate, types};

#[test]
fn decimal_and_datetime_bounds_use_sql_range_text() {
    let decimal = types::NewDecimalDatum(
        types_dependency::decimal::mydecimal::NewDecFromStringForTest("5429.125"),
    );
    let datetime = types::NewTimeDatum(
        types::ParseDatetime(&*types::DefaultStmtNoWarningContext, "2013-11-01")
            .expect("datetime bound"),
    );
    for (bound, text) in [(decimal, "5429.125"), (datetime, "2013-11-01 00:00:00")] {
        let mut range = int_range(0, 0, false, true);
        range.LowVal = vec![types::MinNotNullDatum()];
        range.HighVal = vec![bound.clone()];
        assert_eq!(range.String(), format!("[-inf,{text})"));
        range.LowVal = vec![bound];
        range.HighVal = vec![types::MaxValueDatum()];
        range.LowExclude = true;
        range.HighExclude = false;
        assert_eq!(range.String(), format!("({text},+inf]"));
    }
}

/// 由整型上下界构造 Range；`i64::MIN`/`MAX` 映射为 ±inf 哨兵 Datum。
fn build_range(
    low_vals: &[i64],
    high_vals: &[i64],
    low_exclude: bool,
    high_exclude: bool,
) -> Range {
    let datums = |values: &[i64]| {
        values
            .iter()
            .map(|value| match *value {
                i64::MIN => types::MinNotNullDatum(),
                i64::MAX => types::MaxValueDatum(),
                value => types::NewIntDatum(value),
            })
            .collect()
    };
    Range {
        LowVal: datums(low_vals),
        HighVal: datums(high_vals),
        LowExclude: low_exclude,
        HighExclude: high_exclude,
        Collators: collate::GetBinaryCollatorSlice(low_vals.len().max(high_vals.len())),
    }
}

/// 计算两 Range 交集，并断言比较过程无错误。
fn intersection(left: &Range, right: &Range) -> Option<Range> {
    let (result, error) = left.IntersectRange((*types::StrictContext).clone(), right);
    assert!(error.is_none());
    result
}

fn range_strings(ranges: &Ranges) -> Vec<String> {
    ranges.iter().map(Range::String).collect()
}

/// 验证 Range 的 String 展示与 IsPointNonNullable 点范围判定。
#[test]
fn test_range() {
    let cases = [
        (int_range(1, 1, false, false), "[1,1]", true),
        (int_range(1, 1, false, true), "[1,1)", false),
        (int_range(1, 2, true, true), "(1,2)", false),
        (
            build_range(&[i64::MIN], &[1], false, true),
            "[-inf,1)",
            false,
        ),
    ];
    for (range, expected, is_point) in cases {
        assert_eq!(range.String(), expected);
        assert_eq!(
            range.IsPointNonNullable((*types::StrictContext).clone()),
            is_point
        );
    }

    let string_point = Range {
        LowVal: vec![types::NewStringDatum("abc".to_owned())],
        HighVal: vec![types::NewStringDatum("abc".to_owned())],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Range::default()
    };
    assert!(string_point.IsPointNonNullable((*types::StrictContext).clone()));

    let mismatched = Range {
        LowVal: vec![types::NewIntDatum(1)],
        HighVal: vec![types::NewIntDatum(1), types::NewIntDatum(1)],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Range::default()
    };
    assert!(!mismatched.IsPointNonNullable((*types::StrictContext).clone()));

    let float_range = Range {
        LowVal: vec![types::NewFloat64Datum(1.1)],
        HighVal: vec![types::NewFloat64Datum(1.9)],
        HighExclude: true,
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Range::default()
    };
    assert_eq!(float_range.String(), "[1.1,1.9)");
}

/// Go's `%v` formatting uses the user-facing ENUM/SET values rather than the
/// implementation's debug representation.
#[test]
fn test_range_string_formats_mysql_named_values() {
    let enum_datum = types::NewMysqlEnumDatum(types::Enum {
        Name: "red".to_owned(),
        Value: 1,
    });
    let set_datum = types::NewMysqlSetDatum(
        types::Set {
            Name: "read,write".to_owned(),
            Value: 3,
        },
        String::new(),
    );
    let range = Range {
        LowVal: vec![enum_datum.clone(), set_datum.clone()],
        HighVal: vec![enum_datum, set_datum],
        Collators: collate::GetBinaryCollatorSlice(2),
        ..Range::default()
    };

    assert_eq!(
        range.String(),
        "[\"red\" \"read,write\",\"red\" \"read,write\"]"
    );
}

/// 验证有符号/无符号 handle 下的 IsFullRange 判定。
#[test]
fn test_is_full_range() {
    let full = Range {
        LowVal: vec![types::MinNotNullDatum()],
        HighVal: vec![types::MaxValueDatum()],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Range::default()
    };
    assert!(full.IsFullRange(false));

    let unsigned = Range {
        LowVal: vec![types::NewUintDatum(0)],
        HighVal: vec![types::NewUintDatum(u64::MAX)],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Range::default()
    };
    assert!(unsigned.IsFullRange(true));
    assert!(!int_range(1, 9, false, false).IsFullRange(false));

    assert!(
        !Range {
            LowVal: vec![types::MaxValueDatum()],
            HighVal: vec![types::MinNotNullDatum()],
            Collators: collate::GetBinaryCollatorSlice(1),
            ..Range::default()
        }
        .IsFullRange(false)
    );

    let mut null = types::MinNotNullDatum();
    null.SetNull();
    assert!(
        Range {
            LowVal: vec![null.clone()],
            HighVal: vec![types::NewUintDatum(u64::MAX)],
            Collators: collate::GetBinaryCollatorSlice(1),
            ..Range::default()
        }
        .IsFullRange(false)
    );
    assert!(
        !Range {
            LowVal: vec![null.clone()],
            HighVal: vec![null],
            Collators: collate::GetBinaryCollatorSlice(1),
            ..Range::default()
        }
        .IsFullRange(false)
    );
}

/// 验证单 Range 与 Ranges 列表的 MemUsage 估算。
#[test]
fn test_range_mem_usage() {
    let integers = int_range(0, 1, false, false);
    let expected = EmptyRangeSize + 2 * types::EmptyDatumSize + 16;
    assert_eq!(integers.MemUsage(), expected);

    let strings = Range {
        LowVal: vec![types::NewStringDatum("abcde".to_owned())],
        HighVal: vec![types::NewStringDatum("fghij".to_owned())],
        Collators: collate::GetBinaryCollatorSlice(1),
        ..Range::default()
    };
    assert!(strings.MemUsage() > integers.MemUsage());
    assert_eq!(
        Ranges(vec![integers.clone(), strings.clone()]).MemUsage(),
        integers.MemUsage() + strings.MemUsage()
    );
}

/// 验证 Ranges.IntersectRanges 的多段两两交集结果。
#[test]
fn test_intersection_list() {
    let left = Ranges(vec![
        build_range(&[100, 0], &[100, i64::MAX], true, false),
        build_range(&[100], &[i64::MAX], true, false),
    ]);
    let right = Ranges(vec![
        build_range(&[i64::MIN], &[101], false, true),
        build_range(&[101, i64::MIN], &[101, 10], false, true),
    ]);
    let result = left
        .IntersectRanges((*types::StrictContext).clone(), right)
        .expect("matching collators");
    let strings: Vec<_> = result.iter().map(Range::String).collect();
    assert_eq!(
        strings,
        ["(100 0,100 +inf]", "(100,101)", "[101 -inf,101 10)"]
    );
}

/// 验证不相交或边界互斥时交集为空。
#[test]
fn test_intersection_empty() {
    let cases = [
        (int_range(1, 2, false, false), int_range(3, 4, false, false)),
        (int_range(1, 2, true, false), int_range(3, 4, true, false)),
        (int_range(1, 2, false, true), int_range(3, 4, false, true)),
        (int_range(1, 2, true, true), int_range(3, 4, true, true)),
        (
            build_range(&[1, 2], &[1, 3], false, false),
            build_range(&[1, 3], &[1, 4], true, false),
        ),
        (
            build_range(&[i64::MIN], &[1], false, false),
            build_range(&[2], &[i64::MAX], false, false),
        ),
        (
            build_range(&[1, 1, 2], &[1, 1, 5], false, false),
            build_range(&[1, 2], &[1, 3], true, true),
        ),
        (
            build_range(&[100, 0], &[100, i64::MAX], true, false),
            build_range(&[i64::MIN, i64::MIN], &[100, i64::MIN], false, false),
        ),
        (
            build_range(&[100, 0], &[100, i64::MAX], true, false),
            build_range(&[i64::MIN], &[100], false, true),
        ),
        (int_range(5, 5, false, false), int_range(5, 9, true, false)),
        (int_range(1, 1, false, false), int_range(5, 9, true, false)),
        (
            build_range(&[1], &[1], false, false),
            build_range(&[5, 1], &[5, i64::MAX], true, false),
        ),
    ];
    for (left, right) in cases {
        assert!(intersection(&left, &right).is_none());
        assert!(intersection(&right, &left).is_none());
    }
}

/// 验证内层区间完全落在外层时，交集等于内层（含开闭区间）。
#[test]
fn test_intersection_subset() {
    let nullable_point = Range {
        LowVal: vec![types::NewIntDatum(1), types::Datum::default()],
        HighVal: vec![types::NewIntDatum(1), types::Datum::default()],
        Collators: collate::GetBinaryCollatorSlice(2),
        ..Range::default()
    };
    for exclude in [false, true] {
        for lower in [false, true] {
            let mut prefix = build_range(&[0], &[2], false, false);
            if lower {
                prefix.LowVal[0] = types::NewIntDatum(1);
                prefix.LowExclude = exclude;
            } else {
                prefix.HighVal[0] = types::NewIntDatum(1);
                prefix.HighExclude = exclude;
            }
            for reverse in [false, true] {
                let (left, right) = if reverse {
                    (&nullable_point, &prefix)
                } else {
                    (&prefix, &nullable_point)
                };
                let got = intersection(left, right);
                if exclude {
                    assert!(
                        got.is_none(),
                        "exclusive prefix must not intersect nullable suffix: left={} right={}",
                        left.String(),
                        right.String()
                    );
                } else {
                    assert_eq!(
                        got.expect("closed prefix must include nullable suffix")
                            .String(),
                        nullable_point.String()
                    );
                }
            }
        }
    }

    let cases = [
        (
            int_range(1, 5, false, false),
            int_range(2, 4, false, false),
            "[2,4]",
        ),
        (
            int_range(1, 5, true, false),
            int_range(2, 4, true, false),
            "(2,4]",
        ),
        (
            int_range(1, 5, false, true),
            int_range(2, 4, false, true),
            "[2,4)",
        ),
        (
            int_range(1, 5, true, true),
            int_range(2, 4, true, true),
            "(2,4)",
        ),
        (
            build_range(&[i64::MIN], &[5], false, false),
            build_range(&[2], &[4], false, false),
            "[2,4]",
        ),
        (
            build_range(&[1, 1, i64::MIN], &[1, 1, 15], false, false),
            build_range(&[1, 1], &[1, 1], false, false),
            "[1 1 -inf,1 1 15]",
        ),
        (
            build_range(&[1, 2], &[1, 3], false, false),
            build_range(&[1, 3], &[1, 4], false, false),
            "[1 3,1 3]",
        ),
    ];
    for (outer, inner, expected) in cases {
        assert_eq!(intersection(&outer, &inner).unwrap().String(), expected);
        assert_eq!(intersection(&inner, &outer).unwrap().String(), expected);
    }
}

/// 验证部分重叠时取公共区间，交换左右结果一致。
#[test]
fn test_intersection_overlap() {
    let cases = [
        (
            int_range(1, 5, false, false),
            int_range(2, 7, false, false),
            "[2,5]",
        ),
        (
            int_range(1, 5, true, false),
            int_range(2, 7, true, false),
            "(2,5]",
        ),
        (
            int_range(1, 5, false, true),
            int_range(2, 7, false, true),
            "[2,5)",
        ),
        (
            int_range(1, 5, true, true),
            int_range(2, 7, true, true),
            "(2,5)",
        ),
        (
            build_range(&[i64::MIN], &[5], false, false),
            build_range(&[2], &[14], false, false),
            "[2,5]",
        ),
        (
            build_range(&[1, 1, i64::MIN], &[1, 1, 15], false, false),
            build_range(&[1, 1, 4], &[1, 1, 25], false, false),
            "[1 1 4,1 1 15]",
        ),
        (
            build_range(&[5], &[5], false, false),
            build_range(&[5, 1], &[5, i64::MAX], true, false),
            "(5 1,5 +inf]",
        ),
    ];
    for (left, right, expected) in cases {
        assert_eq!(intersection(&left, &right).unwrap().String(), expected);
        assert_eq!(intersection(&right, &left).unwrap().String(), expected);
    }
}

/// 验证多列交集保留更细粒度边界，且 collator 数量与列宽一致。
#[test]
fn test_multicolumn_intersection_keeps_granularity() {
    let outer = build_range(&[1, 2], &[1, 5], false, false);
    let inner = build_range(&[1, 3], &[1, 4], true, false);
    let result = intersection(&outer, &inner).unwrap();
    assert_eq!(result.String(), "(1 3,1 4]");
    assert_eq!(result.Collators.len(), 2);
}

/// 验证有序范围线性求交、索引存储顺序、配额回退和非法输入保护。
#[test]
fn test_intersect_sorted_ranges() {
    let context = ranger_context();

    for values in [
        vec![
            types::NewMysqlEnumDatum(types::Enum {
                Name: "a".to_owned(),
                Value: 1,
            }),
            types::NewMysqlEnumDatum(types::Enum {
                Name: "z".to_owned(),
                Value: 2,
            }),
            types::NewMysqlEnumDatum(types::Enum {
                Name: "b".to_owned(),
                Value: 3,
            }),
        ],
        vec![
            types::NewMysqlSetDatum(
                types::Set {
                    Name: "a".to_owned(),
                    Value: 1,
                },
                String::new(),
            ),
            types::NewMysqlSetDatum(
                types::Set {
                    Name: "z".to_owned(),
                    Value: 2,
                },
                String::new(),
            ),
            types::NewMysqlSetDatum(
                types::Set {
                    Name: "a,z".to_owned(),
                    Value: 3,
                },
                String::new(),
            ),
        ],
    ] {
        let bound = |value: types::Datum| vec![types::NewIntDatum(0), value];
        let wide = Ranges(vec![Range {
            LowVal: bound(values[0].clone()),
            HighVal: bound(values[2].clone()),
            Collators: collate::GetBinaryCollatorSlice(2),
            ..Range::default()
        }]);
        let points = Ranges(
            values
                .into_iter()
                .map(|value| Range {
                    LowVal: bound(value.clone()),
                    HighVal: bound(value),
                    Collators: collate::GetBinaryCollatorSlice(2),
                    ..Range::default()
                })
                .collect(),
        );
        for expected in [Ranges(vec![points[1].clone()]), points.clone()] {
            for reverse in [false, true] {
                let (left, right) = if reverse {
                    (&expected, &wide)
                } else {
                    (&wide, &expected)
                };
                let (actual, fallback) =
                    IntersectSortedRanges(&context, left, right, 0, false).unwrap();
                assert!(!fallback);
                assert_eq!(range_strings(&actual), range_strings(&expected));
            }
        }
    }

    for mysql_bit in [false, true] {
        for width in [-1, 2, 8] {
            let bit = |value| {
                let literal = types::NewBinaryLiteralFromUint(value, width);
                if mysql_bit {
                    types::NewMysqlBitDatum(literal)
                } else {
                    types::NewBinaryLiteralDatum(literal)
                }
            };
            let bound = |value| vec![types::NewIntDatum(1), value];
            let wide = Ranges(vec![Range {
                LowVal: bound(types::MinNotNullDatum()),
                HighVal: bound(bit(512)),
                HighExclude: true,
                Collators: collate::GetBinaryCollatorSlice(2),
                ..Range::default()
            }]);
            let points = Ranges(
                [255, 256, 511, 512]
                    .into_iter()
                    .map(|value| {
                        let datum = bit(value);
                        Range {
                            LowVal: bound(datum.clone()),
                            HighVal: bound(datum),
                            Collators: collate::GetBinaryCollatorSlice(2),
                            ..Range::default()
                        }
                    })
                    .collect(),
            );
            let expected = Ranges(points[..3].to_vec());
            for reverse in [false, true] {
                let (left, right) = if reverse {
                    (&points, &wide)
                } else {
                    (&wide, &points)
                };
                let (actual, fallback) =
                    IntersectSortedRanges(&context, left, right, 0, false).unwrap();
                assert!(!fallback);
                assert_eq!(range_strings(&actual), range_strings(&expected));
            }
        }
    }

    for mysql_bit in [false, true] {
        for overflow in [false, true] {
            let mut literal = types::BinaryLiteral(vec![0; 9]);
            literal.0[8] = 255;
            if overflow {
                literal.0[0] = 1;
            }
            let datum = if mysql_bit {
                types::NewMysqlBitDatum(literal)
            } else {
                types::NewBinaryLiteralDatum(literal)
            };
            let point = Ranges(vec![Range {
                LowVal: vec![datum.clone()],
                HighVal: vec![datum],
                Collators: collate::GetBinaryCollatorSlice(1),
                ..Range::default()
            }]);
            let wide = Ranges(vec![Range {
                LowVal: vec![types::MinNotNullDatum()],
                HighVal: vec![types::NewUintDatum(512)],
                HighExclude: true,
                Collators: collate::GetBinaryCollatorSlice(1),
                ..Range::default()
            }]);
            for reverse in [false, true] {
                let (left, right) = if reverse {
                    (&point, &wide)
                } else {
                    (&wide, &point)
                };
                let result = IntersectSortedRanges(&context, left, right, 0, false);
                if overflow {
                    assert!(result.is_err());
                } else {
                    let (actual, fallback) = result.unwrap();
                    assert!(!fallback);
                    assert_eq!(range_strings(&actual), range_strings(&point));
                }
            }
        }
    }

    for open in [false, true] {
        let mut left = Ranges::default();
        let mut right = Ranges::default();
        for i in 0_i64..32 {
            left.push(Range {
                LowVal: vec![types::NewIntDatum(i * 3)],
                HighVal: vec![types::NewIntDatum(i * 3 + 1)],
                LowExclude: open,
                Collators: collate::GetBinaryCollatorSlice(1),
                ..Range::default()
            });
            right.push(Range {
                LowVal: vec![types::NewIntDatum(i * 3), types::Datum::default()],
                HighVal: vec![types::NewIntDatum(i * 3 + 2), types::NewIntDatum(2)],
                HighExclude: open,
                Collators: collate::GetBinaryCollatorSlice(2),
                ..Range::default()
            });
        }
        for merge in [false, true] {
            let pairwise = left
                .IntersectRanges(context.TypeCtx.clone(), right.clone())
                .expect("matching collators");
            let expected = UnionRanges(&context, pairwise, merge).unwrap();
            for reverse in [false, true] {
                let (lhs, rhs) = if reverse {
                    (&right, &left)
                } else {
                    (&left, &right)
                };
                let (actual, fallback) =
                    IntersectSortedRanges(&context, lhs, rhs, 0, merge).unwrap();
                assert!(!fallback);
                assert_eq!(range_strings(&actual), range_strings(&expected));

                let (limited, fallback) =
                    IntersectSortedRanges(&context, lhs, rhs, 1, merge).unwrap();
                assert!(fallback);
                assert!(limited.is_empty());
            }
        }
    }

    let make_range = |low, high| build_range(&[low], &[high], false, false);
    let left = Ranges(vec![make_range(0, 10)]);
    let right = Ranges(vec![make_range(0, 1), make_range(2, 3), make_range(4, 10)]);
    for merge in [false, true] {
        let expected = UnionRanges(
            &context,
            left.IntersectRanges(context.TypeCtx.clone(), right.clone())
                .expect("matching collators"),
            merge,
        )
        .unwrap();
        for reverse in [false, true] {
            let (lhs, rhs) = if reverse {
                (&right, &left)
            } else {
                (&left, &right)
            };
            let before = (range_strings(lhs), range_strings(rhs));
            let (actual, fallback) = IntersectSortedRanges(&context, lhs, rhs, 0, merge).unwrap();
            assert!(!fallback);
            assert_eq!(range_strings(&actual), range_strings(&expected));
            assert_eq!(before, (range_strings(lhs), range_strings(rhs)));
        }
    }

    for right in [Ranges::default(), Ranges(vec![make_range(11, 12)])] {
        let (actual, fallback) = IntersectSortedRanges(&context, &left, &right, 0, true).unwrap();
        assert!(!fallback);
        assert!(actual.is_empty());
    }
    for invalid in [
        Ranges(vec![make_range(3, 4), make_range(0, 1)]),
        Ranges(vec![make_range(0, 3), make_range(2, 4)]),
    ] {
        assert!(IntersectSortedRanges(&context, &left, &invalid, 0, true).is_err());
    }
}

/// 以 Go benchmark 的规模做确定性烟测，防止线性扫描退化或漏掉不相交输入。
#[test]
fn benchmark_intersect_sorted_ranges() {
    let context = ranger_context();
    for size in [16_i64, 128, 1024] {
        for disjoint in [false, true] {
            let mut left = Ranges::default();
            let mut right = Ranges::default();
            for i in 0..size {
                left.push(build_range(&[i * 4], &[i * 4 + 1], false, false));
                let start = i * 4 + if disjoint { 2 } else { 0 };
                right.push(build_range(&[start], &[start + 1], false, false));
            }
            let (actual, fallback) =
                IntersectSortedRanges(&context, &left, &right, 0, true).unwrap();
            assert!(!fallback);
            assert_eq!(actual.len(), if disjoint { 0 } else { size as usize });
        }
    }
}
