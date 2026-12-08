// Copyright 2026 AsterSQL.
// Copyright 2022 PingCAP, Inc.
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

use crate::find_best_task::{AccessPath, Datum, IndexInfo, Range};
use crate::indexmerge_path::{
    IndexMergeDataSource, IndexMergeHint, SINGLE_VALUE_MV_TP, checkAccessFilter4IdxCol,
    cleanAccessPathForFTS, cleanAccessPathForMVIndexHint, collectMVCoveredJSONConds,
    generateANDIndexMerge4MVIndex, generateIndexMergePath, generateMVIndexMergePartialPaths4And,
    indexMergeContainSpecificIndex, isSafeTypeConversion4MVIndexRange,
    mvIndexRangeCoversJSONPredicates, rangesRestrictColumnToPoint,
};
use crate::task::{Expression, FieldType, StoreType, TypeCode};
use std::collections::HashSet;

fn field_type(code: TypeCode, unsigned: bool) -> FieldType {
    FieldType {
        code,
        flen: 0,
        decimal: 0,
        unsigned,
    }
}

fn index(columns: Vec<usize>, multi_valued: bool) -> IndexInfo {
    IndexInfo {
        columns,
        prefix_lengths: Vec::new(),
        unique: false,
        global: false,
        multi_valued,
        vector: false,
    }
}

fn index_path(column: usize, multi_valued: bool) -> AccessPath {
    AccessPath {
        index: Some(index(vec![column], multi_valued)),
        ..AccessPath::default()
    }
}

#[test]
fn singleton_and_empty_mv_arrays_match_go_filter_classification() {
    let singleton = Expression {
        name: "json-overlaps:[7]".into(),
        column: Some(1),
        ..Expression::default()
    };
    assert_eq!(
        checkAccessFilter4IdxCol(&singleton, Some(1)),
        (true, SINGLE_VALUE_MV_TP)
    );

    let empty = Expression {
        name: "json-contains:[]".into(),
        column: Some(1),
        ..Expression::default()
    };
    assert_eq!(checkAccessFilter4IdxCol(&empty, Some(1)), (false, 0));
}

#[test]
fn mv_range_conversion_uses_go_eval_type_families() {
    assert!(isSafeTypeConversion4MVIndexRange(
        &field_type(TypeCode::Int, false),
        &field_type(TypeCode::UInt, true),
    ));
    assert!(isSafeTypeConversion4MVIndexRange(
        &field_type(TypeCode::String, false),
        &field_type(TypeCode::Bytes, false),
    ));
    assert!(!isSafeTypeConversion4MVIndexRange(
        &field_type(TypeCode::Float, false),
        &field_type(TypeCode::Decimal, false),
    ));
}

#[test]
fn specific_index_search_descends_nested_index_merge_paths() {
    let nested = AccessPath {
        partial_index_paths: vec![AccessPath {
            partial_index_paths: vec![index_path(9, true)],
            ..AccessPath::default()
        }],
        ..AccessPath::default()
    };
    assert!(indexMergeContainSpecificIndex(&nested, &HashSet::from([9])));
}

#[test]
fn mv_hint_cleanup_prunes_only_after_finding_a_valid_merge_path() {
    let normal = index_path(1, false);
    let invalid_merge = AccessPath {
        partial_index_paths: vec![index_path(2, true)],
        ..AccessPath::default()
    };
    let mut no_match = IndexMergeDataSource {
        index_merge_hints: vec![IndexMergeHint { indexes: vec![9] }],
        ..IndexMergeDataSource::default()
    };
    no_match.source.paths = vec![normal.clone(), invalid_merge.clone()];
    cleanAccessPathForMVIndexHint(&mut no_match);
    assert_eq!(no_match.source.paths.len(), 2);

    let valid_merge = AccessPath {
        partial_index_paths: vec![index_path(9, true)],
        ..AccessPath::default()
    };
    let mut matched = IndexMergeDataSource {
        index_merge_hints: vec![IndexMergeHint { indexes: vec![9] }],
        ..IndexMergeDataSource::default()
    };
    matched.source.paths = vec![normal, invalid_merge, valid_merge];
    cleanAccessPathForMVIndexHint(&mut matched);
    assert_eq!(matched.source.paths.len(), 1);
    assert!(indexMergeContainSpecificIndex(
        &matched.source.paths[0],
        &HashSet::from([9])
    ));
}

#[test]
fn fts_cleanup_keeps_only_tiflash_and_errors_when_unavailable() {
    let mut ds = IndexMergeDataSource {
        fts_indexes: HashSet::from([7]),
        ..IndexMergeDataSource::default()
    };
    ds.source.paths = vec![
        AccessPath {
            store: Some(StoreType::TiKv),
            ..AccessPath::default()
        },
        AccessPath {
            store: Some(StoreType::TiFlash),
            ..AccessPath::default()
        },
    ];
    cleanAccessPathForFTS(&mut ds).expect("TiFlash path must satisfy FTS");
    assert_eq!(ds.source.paths.len(), 1);
    assert_eq!(ds.source.paths[0].store, Some(StoreType::TiFlash));

    ds.source.paths = vec![AccessPath {
        store: Some(StoreType::TiKv),
        ..AccessPath::default()
    }];
    assert!(cleanAccessPathForFTS(&mut ds).is_err());
}

#[test]
fn test_generatemv_index_merge_partial_paths4_and_commit_50f33bc() {
    let mut path = index_path(1, true);
    path.index.as_mut().unwrap().columns.push(2);
    let mut ds = IndexMergeDataSource::default();
    ds.source.paths.push(path);
    let filters = [
        Expression {
            name: "member-of:1".into(),
            column: Some(1),
            ..Default::default()
        },
        Expression {
            name: "ge:100".into(),
            column: Some(2),
            ..Default::default()
        },
        Expression {
            name: "lt:200".into(),
            column: Some(2),
            ..Default::default()
        },
    ];
    let (parts, used) = generateMVIndexMergePartialPaths4And(&ds, 1, &filters).unwrap();
    assert_eq!(used.len(), 3);
    assert_eq!(parts.len(), 1);
    let range = &parts[0].ranges[0];
    assert_eq!(range.low, [Datum::Int(1), Datum::Int(100)]);
    assert_eq!(range.high, [Datum::Int(1), Datum::Int(200)]);
    assert!(!range.low_exclusive);
    assert!(range.high_exclusive);

    ds.enable_index_merge = true;
    ds.source.conditions = filters.to_vec();
    generateIndexMergePath(&mut ds).unwrap();
    let candidate = &ds.source.paths[1];
    assert!(candidate.table_filters.is_empty());
    let scan = &candidate.partial_index_paths[0].ranges[0];
    assert_eq!(scan.low, range.low);
    assert_eq!(scan.high, range.high);
    assert_eq!(scan.low_exclusive, range.low_exclusive);
    assert_eq!(scan.high_exclusive, range.high_exclusive);
}

fn mv_predicate(column: usize, name: &str) -> Expression {
    Expression {
        column: Some(column),
        name: name.into(),
        ..Default::default()
    }
}

#[test]
fn test_convert_to_index_merge_scan_commit_2f3a066_exact_range_detection() {
    let index = index(vec![5, 7], true);
    let json = mv_predicate(7, "json-overlaps:[3]");
    let ordinary = mv_predicate(5, "eq:11");
    let exact = AccessPath {
        ranges: vec![Range {
            low: vec![Datum::Int(11), Datum::Int(3)],
            high: vec![Datum::Int(11), Datum::Int(3)],
            ..Range::default()
        }],
        ..AccessPath::default()
    };

    assert!(rangesRestrictColumnToPoint(&exact.ranges, 1));
    assert!(mvIndexRangeCoversJSONPredicates(
        &index,
        std::slice::from_ref(&exact),
        &[ordinary.clone(), json.clone()],
    ));
    assert_eq!(
        collectMVCoveredJSONConds(&[ordinary, json.clone()])
            .iter()
            .map(|condition| condition.name.as_str())
            .collect::<Vec<_>>(),
        ["json-overlaps:[3]"]
    );

    let inexact = AccessPath {
        ranges: vec![Range {
            low: vec![Datum::Int(11), Datum::Int(3)],
            high: vec![Datum::Int(11), Datum::Int(4)],
            ..Range::default()
        }],
        ..AccessPath::default()
    };
    assert!(!mvIndexRangeCoversJSONPredicates(
        &index,
        &[inexact],
        std::slice::from_ref(&json),
    ));

    let mut floating = json;
    floating.return_type = Some(field_type(TypeCode::Float, false));
    assert!(!mvIndexRangeCoversJSONPredicates(
        &index,
        &[exact],
        &[floating],
    ));
}

#[test]
fn test_generatemv_index_merge_partial_paths4_and_commit_50f33bc_leading_points_and_residuals() {
    let mut path = index_path(1, true);
    path.index.as_mut().unwrap().columns.extend([2, 3, 4]);
    let mut ds = IndexMergeDataSource::default();
    ds.source.paths.push(path);
    for leading in [["gt:1", "in:[2,3]"], ["in:[2,3]", "gt:1"]] {
        let filters = [
            mv_predicate(1, leading[0]),
            mv_predicate(1, leading[1]),
            mv_predicate(2, "member-of:1"),
            mv_predicate(2, "member-of:2"),
            mv_predicate(3, "le:5"),
            mv_predicate(4, "eq:1"),
        ];
        let (parts, used) = generateMVIndexMergePartialPaths4And(&ds, 1, &filters).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(used.len(), 4);
        assert!(
            !used
                .values()
                .any(|filter| filter.name == "gt:1" || filter.column == Some(4))
        );
        for (part, array_value) in parts.iter().zip([1, 2]) {
            assert_eq!(part.ranges.len(), 2);
            for (range, leading_value) in part.ranges.iter().zip([2, 3]) {
                assert_eq!(
                    range.low,
                    [
                        Datum::Int(leading_value),
                        Datum::Int(array_value),
                        Datum::Null
                    ]
                );
                assert_eq!(
                    range.high,
                    [
                        Datum::Int(leading_value),
                        Datum::Int(array_value),
                        Datum::Int(5)
                    ]
                );
                assert!(range.low_exclusive);
                assert!(!range.high_exclusive);
            }
        }
    }
    let (parts, _) = generateMVIndexMergePartialPaths4And(
        &ds,
        1,
        &[mv_predicate(1, "gt:1"), mv_predicate(2, "member-of:1")],
    )
    .unwrap();
    assert!(
        parts.is_empty(),
        "a range cannot reach a following array column"
    );
}

#[test]
fn test_generatemv_index_merge_partial_paths4_and_commit_50f33bc_single_index_modes() {
    for (predicate, values) in [
        ("member-of:1", &[1][..]),
        ("json-contains:[1,2]", &[1, 2][..]),
        ("json-overlaps:[1,2]", &[1, 2][..]),
    ] {
        let mut path = index_path(1, true);
        path.index.as_mut().unwrap().columns.extend([2, 3]);
        let mut ds = IndexMergeDataSource::default();
        ds.source.paths.push(path);
        let filters = [
            mv_predicate(1, predicate),
            mv_predicate(2, "eq:5"),
            mv_predicate(3, "gt:100"),
        ];
        generateANDIndexMerge4MVIndex(&mut ds, 1, &filters).unwrap();
        let candidate = &ds.source.paths[1];
        assert_eq!(candidate.partial_index_paths.len(), values.len());
        assert!(candidate.table_filters.is_empty());
        for (part, &value) in candidate.partial_index_paths.iter().zip(values) {
            let range = &part.ranges[0];
            assert_eq!(
                range.low,
                [Datum::Int(value), Datum::Int(5), Datum::Int(100)]
            );
            assert_eq!(range.high, [Datum::Int(value), Datum::Int(5)]);
            assert!(range.low_exclusive);
            assert!(!range.high_exclusive);
        }
    }
}

#[test]
fn test_generatemv_index_merge_partial_paths4_and_commit_50f33bc_ineligible_ranges() {
    for (bound, prefix) in [("gt:\"abc\"", Some(10)), ("gt:column:a", None)] {
        let mut path = index_path(1, true);
        let index = path.index.as_mut().unwrap();
        index.columns.push(2);
        index.prefix_lengths = vec![None, prefix];
        let mut ds = IndexMergeDataSource::default();
        ds.source.paths.push(path);
        let filters = [mv_predicate(1, "member-of:1"), mv_predicate(2, bound)];
        generateANDIndexMerge4MVIndex(&mut ds, 1, &filters).unwrap();
        let candidate = &ds.source.paths[1];
        assert_eq!(candidate.table_filters[0].name, bound);
        let part = &candidate.partial_index_paths[0];
        assert_eq!(part.access_conditions.len(), 1);
        assert!(part.ranges[0].is_point_non_nullable());
    }

    let mut path = index_path(1, true);
    let index = path.index.as_mut().unwrap();
    index.columns.push(2);
    index.prefix_lengths = vec![None, Some(10)];
    let mut ds = IndexMergeDataSource::default();
    ds.source.paths.push(path);
    let mut bound = mv_predicate(2, "gt:\"abc\"");
    bound.return_type = Some(FieldType {
        flen: 10,
        ..field_type(TypeCode::String, false)
    });
    generateANDIndexMerge4MVIndex(&mut ds, 1, &[mv_predicate(1, "member-of:1"), bound]).unwrap();
    let candidate = &ds.source.paths[1];
    assert!(candidate.table_filters.is_empty());
    let range = &candidate.partial_index_paths[0].ranges[0];
    assert_eq!(range.low, [Datum::Int(1), Datum::Bytes(b"abc".to_vec())]);
    assert!(range.low_exclusive);
}
