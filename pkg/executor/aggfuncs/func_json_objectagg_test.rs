// Copyright 2026 AsterSQL.
// Copyright 2020 PingCAP, Inc.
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

// JSON_OBJECTAGG 聚合的单元测试。
//
// 覆盖重复键、NULL 键错误以及更新和合并的内存增量。

use crate::aggfuncs::{DEF_INT64_SIZE, DEF_INTERFACE_SIZE, SpillValue};
use crate::func_json_arrayagg::JsonArrayAgg;
use crate::func_json_objectagg::JsonObjectAgg;
use astersql_parser_mysql::r#type as mysql;
use astersql_util_serialization::{
    chunk::NewChunkWithCapacity,
    types::{CreateBinaryJSON, JsonValue, NewFieldType, Opaque},
};
use std::collections::BTreeMap;

#[test]
fn test_json_agg_input_buffer_reuse() {
    for (type_code, width) in [
        (mysql::TypeBlob, 2),
        (mysql::TypeVarString, 2),
        (mysql::TypeBit, 2),
        (mysql::TypeString, 16),
    ] {
        let mut input = NewChunkWithCapacity(
            vec![NewFieldType(mysql::TypeVarString), NewFieldType(type_code)],
            1,
        );
        let mut object = JsonObjectAgg::default();
        let mut array = JsonArrayAgg::default();
        for key in ["a", "b", "c"] {
            input.Reset();
            let mut bytes = vec![0; width];
            bytes[0] = key.as_bytes()[0];
            input.AppendString(0, key);
            input.AppendBytes(1, &bytes);

            let row = input.GetRow(0);
            let value = SpillValue::Opaque(Opaque {
                TypeCode: type_code,
                Buf: row.GetBytes(1),
            });
            object
                .update([(Some(row.GetString(0)), value.clone())])
                .unwrap();
            array.update([value]);
        }
        input.Reset();
        input.AppendString(0, "x");
        input.AppendBytes(1, &vec![255; width]);

        let opaque = |value: &SpillValue| {
            let SpillValue::Opaque(value) = value else {
                panic!("expected opaque JSON, got {value:?}");
            };
            JsonValue::Opaque(value.clone())
        };
        let actual_object = CreateBinaryJSON(
            object
                .result()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), opaque(value)))
                .collect::<BTreeMap<_, _>>(),
        );
        let actual_array = CreateBinaryJSON(
            array
                .result()
                .unwrap()
                .iter()
                .map(opaque)
                .collect::<Vec<_>>(),
        );
        let expected_object = ["a", "b", "c"]
            .into_iter()
            .map(|key| {
                let mut bytes = vec![0; width];
                bytes[0] = key.as_bytes()[0];
                (
                    key.to_owned(),
                    JsonValue::Opaque(Opaque {
                        TypeCode: type_code,
                        Buf: bytes,
                    }),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let expected_array =
            CreateBinaryJSON(expected_object.values().cloned().collect::<Vec<_>>());
        assert_eq!(actual_array, expected_array, "MySQL type {type_code}");
        assert_eq!(
            actual_object,
            CreateBinaryJSON(expected_object),
            "MySQL type {type_code}"
        );
    }
}

/// 校验同名 key 后写覆盖，以及 NULL key 触发包含 "NULL member names" 的错误。
#[test]
fn json_objectagg_overwrites_duplicate_keys_and_rejects_null_keys() {
    // 同一 key 连续写入时保留最后一次的 value。
    let mut object = JsonObjectAgg::default();
    object
        .update([
            (Some("k".into()), SpillValue::Int64(1)),
            (Some("k".into()), SpillValue::Int64(2)),
        ])
        .unwrap();
    assert_eq!(
        object.result().unwrap().get("k"),
        Some(&SpillValue::Int64(2))
    );
    // key 为 None 应对齐 MySQL：拒绝 NULL 成员名。
    let error = object
        .update([(None, SpillValue::String("invalid".into()))])
        .unwrap_err();
    assert!(error.0.contains("NULL member names"));
}

#[test]
fn test_mem_json_objectagg_replacement_string() {
    assert_replacement_deltas(
        &[
            (SpillValue::SqlNull, 0),
            (SpillValue::String("a".into()), 1),
            (SpillValue::String("x".repeat(4096)), 4096),
            (SpillValue::String("b".into()), 1),
            (SpillValue::String("c".into()), 1),
            (SpillValue::SqlNull, 0),
            (SpillValue::SqlNull, 0),
            (SpillValue::String("d".into()), 1),
        ],
        JsonValue::from("d"),
    );
}

#[test]
fn test_mem_json_objectagg_replacement_json() {
    let small = CreateBinaryJSON("a");
    let large = CreateBinaryJSON("x".repeat(4096));
    let small_size = small.Value.len() as i64 + 1;
    let large_size = large.Value.len() as i64 + 1;
    assert_replacement_deltas(
        &[
            (SpillValue::SqlNull, 0),
            (SpillValue::BinaryJson(small.clone()), small_size),
            (SpillValue::BinaryJson(large), large_size),
            (SpillValue::BinaryJson(small.clone()), small_size),
            (SpillValue::BinaryJson(small.clone()), small_size),
            (SpillValue::SqlNull, 0),
            (SpillValue::SqlNull, 0),
            (SpillValue::BinaryJson(small.clone()), small_size),
        ],
        JsonValue::from(small),
    );
}

#[test]
fn test_mem_json_objectagg_replacement_opaque() {
    let opaque = |bytes: Vec<u8>| Opaque {
        TypeCode: mysql::TypeBlob,
        Buf: bytes,
    };
    assert_replacement_deltas(
        &[
            (SpillValue::SqlNull, 0),
            (SpillValue::Opaque(opaque(b"a".to_vec())), 2),
            (SpillValue::Opaque(opaque(vec![b'x'; 4096])), 4097),
            (SpillValue::Opaque(opaque(b"b".to_vec())), 2),
            (SpillValue::Opaque(opaque(b"c".to_vec())), 2),
            (SpillValue::SqlNull, 0),
            (SpillValue::SqlNull, 0),
            (SpillValue::Opaque(opaque(b"d".to_vec())), 2),
        ],
        JsonValue::Opaque(opaque(b"d".to_vec())),
    );
}

#[test]
fn test_mem_json_objectagg_replacement_integer() {
    assert_replacement_deltas(
        &[
            (SpillValue::SqlNull, 0),
            (SpillValue::Int64(1), DEF_INT64_SIZE),
            (SpillValue::Int64(2), DEF_INT64_SIZE),
            (SpillValue::SqlNull, 0),
            (SpillValue::SqlNull, 0),
            (SpillValue::Int64(3), DEF_INT64_SIZE),
        ],
        JsonValue::I64(3),
    );
}

fn assert_replacement_deltas(values: &[(SpillValue, i64)], final_value: JsonValue) {
    #[derive(Debug, Clone, Copy)]
    enum Mode {
        Update,
        Merge,
        Batch,
    }

    const KEY: &str = "duplicate";
    let initial_cost = KEY.len() as i64 + DEF_INTERFACE_SIZE;
    let expected = CreateBinaryJSON(BTreeMap::from([(KEY.to_owned(), final_value)]));
    let row = |value: &SpillValue| (Some(KEY.to_owned()), value.clone());

    for mode in [Mode::Update, Mode::Merge, Mode::Batch] {
        let mut object = JsonObjectAgg::default();
        for pass in 0..2 {
            match mode {
                Mode::Batch => {
                    let delta = object
                        .update(values.iter().map(|(value, _)| row(value)))
                        .unwrap();
                    assert_eq!(
                        delta,
                        initial_cost + values.last().unwrap().1,
                        "{mode:?}, pass {pass}"
                    );
                }
                Mode::Update | Mode::Merge => {
                    let mut previous_size = 0;
                    for (index, (value, size)) in values.iter().enumerate() {
                        let delta = match mode {
                            Mode::Merge => {
                                let mut source = JsonObjectAgg::default();
                                source.update([row(value)]).unwrap();
                                object.merge(&source)
                            }
                            _ => object.update([row(value)]).unwrap(),
                        };
                        let expected_delta = if index == 0 {
                            initial_cost + size
                        } else {
                            size - previous_size
                        };
                        assert_eq!(
                            delta, expected_delta,
                            "{mode:?}, pass {pass}, value {index}"
                        );
                        assert_eq!(object.result().unwrap().get(KEY), Some(value));
                        previous_size = *size;
                    }
                }
            }

            let members = object.result().unwrap().iter().map(|(key, value)| {
                let value = match value {
                    SpillValue::SqlNull => JsonValue::Null,
                    SpillValue::String(value) => JsonValue::from(value.as_str()),
                    SpillValue::BinaryJson(value) => JsonValue::from(value.clone()),
                    SpillValue::Opaque(value) => JsonValue::Opaque(value.clone()),
                    SpillValue::Int64(value) => JsonValue::I64(*value),
                    other => panic!("unexpected member {other:?}"),
                };
                (key.clone(), value)
            });
            assert_eq!(
                CreateBinaryJSON(members.collect::<BTreeMap<_, _>>()),
                expected,
                "{mode:?}, pass {pass}"
            );
            object.reset();
            assert!(object.result().is_none());
        }
    }
}
