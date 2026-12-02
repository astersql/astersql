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

// Mutation 一致性检查的单元测试。
//
// 重点验证行与索引变更之间的 handle、索引列值和操作类型约束，以及与 Go 实现
// 一致的跳过条件；测试数据刻意保持最小化，以便直接定位失败的契约。

use crate::mutation_checker::{
    ConsistencyError, IndexLayout, Mutation, MutationFlags, MvIndexSortedElems,
    check_data_consistency, check_handle_consistency, check_index_keys,
    check_row_insertion_consistency, compare_index_and_value, compare_index_data_with_mv_cache,
};
use std::collections::HashMap;
use types_dependency::datum::{
    CompareBinaryJSON, Datum as SqlDatum, NewBytesDatum, NewFloat64Datum, NewIntDatum,
    NewJSONDatum, NewStringDatum, NewUintDatum, ParseBinaryJSONFromString,
};

/// 构造一个索引列顺序与行列顺序相反的布局，用于验证按偏移取值而非按位置取值。
fn layouts() -> HashMap<i64, IndexLayout> {
    [(
        7,
        IndexLayout {
            id: 7,
            column_offsets: vec![1, 0],
            array_offsets: vec![],
            multi_valued: false,
        },
    )]
    .into_iter()
    .collect()
}

/// 构造后续测试共用的索引变更，调用方只覆盖待验证的 value 与 handle。
fn index_mutation(value: Vec<u8>, handle: Option<i64>) -> Mutation {
    Mutation {
        key: b"index".to_vec(),
        value,
        index_id: 7,
        handle,
        indexed_values: vec![NewBytesDatum(b"seven".to_vec()), NewIntDatum(1)],
        ..Default::default()
    }
}

#[test]
fn scalar_comparison_is_numeric_across_signed_and_unsigned_values() {
    assert_eq!(
        compare_index_and_value(&NewIntDatum(7), &NewUintDatum(7), false),
        Ok(0)
    );
    assert_eq!(
        compare_index_and_value(&NewIntDatum(-1), &NewUintDatum(0), false),
        Ok(1)
    );
    assert_eq!(
        compare_index_and_value(&NewUintDatum(8), &NewIntDatum(7), false),
        Ok(-1)
    );
    assert_eq!(
        compare_index_and_value(&SqlDatum::default(), &SqlDatum::default(), false),
        Ok(0)
    );
    assert_eq!(
        compare_index_and_value(
            &NewBytesDatum(b"a".to_vec()),
            &NewBytesDatum(b"b".to_vec()),
            false
        ),
        Ok(1)
    );
}

#[test]
fn row_insertion_checks_only_values_present_in_encoded_mutation() {
    // 行 value 可能只编码部分列；检查器只核对实际解码出的列及其原始偏移。
    let expected = vec![NewIntDatum(1), NewBytesDatum(b"two".to_vec())];
    let mut mutation = Mutation {
        key: b"row".to_vec(),
        value: b"encoded".to_vec(),
        row_values: vec![(1, NewBytesDatum(b"two".to_vec()))],
        ..Default::default()
    };
    assert_eq!(
        check_row_insertion_consistency(Some(&expected), &mutation),
        Ok(())
    );
    mutation.row_values[0].1 = NewBytesDatum(b"wrong".to_vec());
    assert_eq!(
        check_row_insertion_consistency(Some(&expected), &mutation),
        Err(ConsistencyError::InconsistentRowValue)
    );
    assert_eq!(check_row_insertion_consistency(None, &mutation), Ok(()));
}

#[test]
fn handle_consistency_accepts_matching_put_and_masks_temporary_index_id() {
    let row = Mutation {
        key: b"row".to_vec(),
        value: b"value".to_vec(),
        handle: Some(11),
        ..Default::default()
    };
    let mut index = index_mutation(b"value".to_vec(), Some(11));
    // 临时索引标记占用高位，查找布局前必须先将其屏蔽。
    index.index_id |= 0x7fff_0000_0000_0000_i64;

    assert_eq!(check_handle_consistency(&row, &[index], &layouts()), Ok(()));
}

#[test]
fn handle_consistency_reports_mismatch_and_missing_index() {
    let row = Mutation {
        key: b"row".to_vec(),
        value: b"value".to_vec(),
        handle: Some(11),
        ..Default::default()
    };
    assert_eq!(
        check_handle_consistency(
            &row,
            &[index_mutation(b"value".to_vec(), Some(12))],
            &layouts(),
        ),
        Err(ConsistencyError::InconsistentHandle {
            row_handle: 11,
            index_handle: 12,
            index_id: 7,
        })
    );
    let mut missing = index_mutation(b"value".to_vec(), Some(11));
    missing.index_id = 99;
    assert_eq!(
        check_handle_consistency(&row, &[missing], &layouts()),
        Err(ConsistencyError::MissingIndex(99))
    );
}

#[test]
fn deletes_and_untouched_index_values_skip_handle_check() {
    let row = Mutation {
        key: b"row".to_vec(),
        value: b"value".to_vec(),
        handle: Some(11),
        ..Default::default()
    };
    let deletion = index_mutation(vec![], Some(99));
    let mut untouched = index_mutation(b"value".to_vec(), Some(99));
    untouched.index_id |= 0x7fff_0000_0000_0000_i64;
    untouched.flags = MutationFlags {
        untouched: true,
        ..Default::default()
    };

    // 删除不会写入索引 value，untouched 临时值也不会提交，两者均不要求 handle 匹配。
    assert_eq!(
        check_handle_consistency(&row, &[deletion, untouched], &layouts()),
        Ok(())
    );
}

#[test]
fn untouched_is_skipped_only_for_existing_temporary_indexes() {
    let row = Mutation {
        key: b"row".to_vec(),
        value: b"value".to_vec(),
        handle: Some(11),
        ..Default::default()
    };
    let mut normal = index_mutation(b"value".to_vec(), Some(99));
    normal.flags.untouched = true;
    assert_eq!(
        check_handle_consistency(&row, &[normal], &layouts()),
        Err(ConsistencyError::InconsistentHandle {
            row_handle: 11,
            index_handle: 99,
            index_id: 7,
        })
    );

    let mut missing_temporary = index_mutation(b"value".to_vec(), Some(99));
    missing_temporary.index_id = 99 | 0x7fff_0000_0000_0000_i64;
    missing_temporary.flags.untouched = true;
    assert_eq!(
        check_handle_consistency(&row, &[missing_temporary], &layouts()),
        Err(ConsistencyError::MissingIndex(99))
    );
}

#[test]
fn index_keys_use_insert_row_for_put_and_remove_row_for_delete() {
    // 同一批 mutation 中，PUT 对照新行，空 value 表示的 DELETE 对照旧行。
    let insert = vec![NewIntDatum(1), NewBytesDatum(b"seven".to_vec())];
    let remove = vec![NewIntDatum(2), NewBytesDatum(b"old".to_vec())];
    let put = index_mutation(b"value".to_vec(), Some(1));
    let mut delete = index_mutation(vec![], Some(1));
    delete.indexed_values = vec![NewBytesDatum(b"old".to_vec()), NewIntDatum(2)];

    assert_eq!(
        check_index_keys(Some(&insert), Some(&remove), &[put, delete], &layouts(),),
        Ok(())
    );
}

#[test]
fn index_key_mismatch_identifies_index_and_row_offset() {
    let insert = vec![NewIntDatum(1), NewBytesDatum(b"wrong".to_vec())];
    assert_eq!(
        check_index_keys(
            Some(&insert),
            None,
            &[index_mutation(b"value".to_vec(), Some(1))],
            &layouts(),
        ),
        Err(ConsistencyError::InconsistentIndexedValue {
            index_id: 7,
            column_offset: 1,
        })
    );
}

#[test]
fn missing_source_row_is_not_an_error() {
    assert_eq!(
        check_index_keys(
            None,
            None,
            &[index_mutation(b"value".to_vec(), Some(1))],
            &layouts(),
        ),
        Ok(())
    );
}

#[test]
fn index_keys_skip_untouched_temporary_values_after_layout_lookup() {
    let insert = vec![NewIntDatum(1), NewBytesDatum(b"wrong".to_vec())];
    let mut temporary = index_mutation(b"value".to_vec(), Some(1));
    temporary.index_id |= 0x7fff_0000_0000_0000_i64;
    temporary.flags.untouched = true;
    assert_eq!(
        check_index_keys(Some(&insert), None, &[temporary], &layouts()),
        Ok(())
    );

    let mut missing = index_mutation(b"value".to_vec(), Some(1));
    missing.index_id = 99 | 0x7fff_0000_0000_0000_i64;
    missing.flags.untouched = true;
    assert_eq!(
        check_index_keys(Some(&insert), None, &[missing], &layouts()),
        Err(ConsistencyError::MissingIndex(99))
    );
}

#[test]
fn top_level_checker_has_go_fast_exit_conditions() {
    let bad = index_mutation(b"value".to_vec(), Some(2));
    let row = Mutation {
        key: b"row".to_vec(),
        value: b"value".to_vec(),
        handle: Some(1),
        ..Default::default()
    };
    // 分区表、流水线 DML 或无有效 staging handle 时无法在此可靠校验，应与 Go 一样快退。
    for (partitioned, pipelined, staging) in [(true, false, 1), (false, true, 1), (false, false, 0)]
    {
        assert_eq!(
            check_data_consistency(
                partitioned,
                pipelined,
                staging,
                None,
                None,
                Some(&row),
                std::slice::from_ref(&bad),
                &layouts(),
            ),
            Ok(())
        );
    }
    assert!(matches!(
        check_data_consistency(false, false, 1, None, None, Some(&row), &[bad], &layouts(),),
        Err(ConsistencyError::InconsistentHandle { .. })
    ));
}

fn mv_layout() -> IndexLayout {
    IndexLayout {
        id: 7,
        column_offsets: vec![0],
        array_offsets: vec![0],
        multi_valued: true,
    }
}

fn json_datum(input: &str) -> SqlDatum {
    NewJSONDatum(ParseBinaryJSONFromString(input).unwrap())
}

#[test]
fn TestCompareIndexData() {
    let layout = mv_layout();
    let mismatch = Err(ConsistencyError::InconsistentIndexedValue {
        index_id: layout.id,
        column_offset: 0,
    });
    let large_array = format!(
        "[{}]",
        (0..500)
            .map(|number| number.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let cases = [
        ("hit", large_array.as_str(), NewIntDatum(499), Ok(())),
        ("miss", "[3, 1, 2, 2]", NewIntDatum(4), mismatch.clone()),
        ("empty array", "[]", NewIntDatum(1), Ok(())),
        (
            "typed string hit",
            r#"[1, "a", [2], {"b": 3}]"#,
            NewStringDatum("a".into()),
            Ok(()),
        ),
        (
            "typed string miss",
            r#"[1, "a", [2], {"b": 3}]"#,
            NewStringDatum("b".into()),
            mismatch.clone(),
        ),
        (
            "epsilon only match",
            "[0, -9e-9, -5e-9, 5e-9, 1]",
            NewFloat64Datum(0.0),
            Ok(()),
        ),
        ("JSON null element hit", "[null, 1]", NewIntDatum(1), Ok(())),
        (
            "JSON null element miss",
            "[null, 1]",
            NewIntDatum(2),
            mismatch.clone(),
        ),
        (
            "SQL NULL against nonempty array",
            "[1, 2]",
            SqlDatum::default(),
            mismatch.clone(),
        ),
        (
            "SQL NULL against empty array",
            "[]",
            SqlDatum::default(),
            Ok(()),
        ),
    ];
    let layouts = HashMap::from([(layout.id, layout.clone())]);
    for (name, input, index, expected) in cases {
        let row = [json_datum(input)];
        let mutation = Mutation {
            index_id: layout.id,
            value: vec![1],
            indexed_values: vec![index],
            ..Default::default()
        };
        assert_eq!(
            compare_index_data_with_mv_cache(
                &layout,
                layout.id,
                &row,
                &mutation.indexed_values,
                None
            ),
            expected,
            "uncached: {name}"
        );
        let repeated = vec![mutation; 3];
        assert_eq!(
            check_index_keys(Some(&row), None, &repeated, &layouts),
            expected,
            "cached: {name}"
        );
    }
}

#[test]
fn TestCompareIndexData_cache_gates() {
    let mut layout = mv_layout();
    let mut cache = MvIndexSortedElems::new();
    let row = [json_datum("[1, 2]")];
    let empty_row = [json_datum("[]")];
    let null = [SqlDatum::default()];
    let member = [NewIntDatum(1)];
    let mismatch = Err(ConsistencyError::InconsistentIndexedValue {
        index_id: layout.id,
        column_offset: 0,
    });
    for (input, indexed, expected) in [
        (&row, &null, mismatch.clone()),
        (&empty_row, &null, Ok(())),
        (&null, &null, Ok(())),
    ] {
        assert_eq!(
            compare_index_data_with_mv_cache(&layout, layout.id, input, indexed, Some(&mut cache)),
            expected
        );
        assert_eq!(cache.capacity(), 0);
    }

    layout.multi_valued = false;
    assert_eq!(
        compare_index_data_with_mv_cache(&layout, layout.id, &row, &member, Some(&mut cache)),
        Ok(())
    );
    assert_eq!(cache.capacity(), 0);

    layout.multi_valued = true;
    layout.array_offsets.clear();
    assert_eq!(
        compare_index_data_with_mv_cache(&layout, layout.id, &row, &member, Some(&mut cache)),
        mismatch
    );
    assert_eq!(cache.capacity(), 0);

    layout.array_offsets.push(0);
    let mut invalid_index = SqlDatum::default();
    invalid_index.SetInterface(Box::new(()));
    for cache_arg in [None, Some(&mut cache)] {
        assert!(matches!(
            compare_index_data_with_mv_cache(
                &layout,
                layout.id,
                &row,
                &[invalid_index.clone()],
                cache_arg
            ),
            Err(ConsistencyError::DatumComparison(_))
        ));
    }
    assert_eq!(cache.capacity(), 0);
}

#[test]
fn TestCompareIndexData_binary_search_miss_uses_pairwise_match() {
    let layout = mv_layout();
    let row = [json_datum("[0, -9e-9, -5e-9, 1]")];
    let indexed = [NewFloat64Datum(5e-9)];
    let needle = indexed[0].ToMysqlJSON().unwrap();
    let mut cache = MvIndexSortedElems::new();
    assert_eq!(
        compare_index_data_with_mv_cache(&layout, layout.id, &row, &indexed, Some(&mut cache)),
        Ok(())
    );
    let sorted = &cache[&0];
    assert_eq!(sorted.len(), 4);
    assert!(
        sorted
            .binary_search_by(|elem| CompareBinaryJSON(elem, &needle).cmp(&0))
            .is_err()
    );
    assert_eq!(compare_index_and_value(&row[0], &indexed[0], true), Ok(0));
}

#[test]
fn TestCompareIndexData_caches_follow_source_row_and_column() {
    let mut layout = mv_layout();
    layout.column_offsets = vec![1, 0];
    layout.array_offsets = vec![0, 1];
    let layouts = HashMap::from([(layout.id, layout.clone())]);
    let old = [json_datum("[5, 1]"), json_datum("[6, 2]")];
    let new = [json_datum("[7, 3]"), json_datum("[8, 4]")];
    let put = Mutation {
        index_id: layout.id,
        value: vec![1],
        handle: Some(11),
        indexed_values: vec![NewIntDatum(8), NewIntDatum(7)],
        ..Default::default()
    };
    let mut delete = Mutation {
        index_id: layout.id,
        indexed_values: vec![NewIntDatum(6), NewIntDatum(5)],
        ..Default::default()
    };
    let mut temporary_delete = delete.clone();
    temporary_delete.index_id |= 0x7fff_0000_0000_0000_i64;
    temporary_delete.value = vec![1];
    temporary_delete.flags.temporary_index_delete = true;
    temporary_delete.handle = Some(12);
    let row_put = Mutation {
        key: vec![1],
        handle: Some(11),
        ..Default::default()
    };
    let check = |mutations: &[Mutation]| {
        check_data_consistency(
            false,
            false,
            1,
            Some(&new),
            Some(&old),
            Some(&row_put),
            mutations,
            &layouts,
        )
    };
    assert_eq!(
        check(&[delete.clone(), put.clone(), temporary_delete]),
        Ok(())
    );

    // An insert must not accept an old-row value found in the remove cache.
    let mismatch = Err(ConsistencyError::InconsistentIndexedValue {
        index_id: layout.id,
        column_offset: 1,
    });
    let mut stale_put = put.clone();
    stale_put.indexed_values[0] = NewIntDatum(6);
    assert_eq!(check(&[delete.clone(), stale_put]), mismatch);

    // A delete must not accept an element from a different column of the same row.
    delete.indexed_values[1] = NewIntDatum(6);
    assert_eq!(
        check(&[put, delete]),
        Err(ConsistencyError::InconsistentIndexedValue {
            index_id: layout.id,
            column_offset: 0,
        })
    );
}
