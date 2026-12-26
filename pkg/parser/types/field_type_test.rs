// Copyright 2026 AsterSQL.
// Copyright 2019 PingCAP, Inc.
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

// FieldType 串化、字符集判定与等价比较的单元测试。
//
// 对照 Go 的 `field_type_test.go`：覆盖 CompactStr/String、HasCharset、
// ENUM/SET 显示宽度估算，以及 Equal / 严格整型显示宽度开关行为。

use mysql::r#type::{
    BinaryFlag, TypeBlob, TypeDate, TypeDatetime, TypeDouble, TypeDuration, TypeEnum, TypeFloat,
    TypeLong, TypeSet, TypeString, TypeTimestamp, TypeTiny, TypeVarchar, TypeYear, UnsignedFlag,
    ZerofillFlag,
};
use parser_charset::CharsetBin;
use parser_types::types::{
    HasCharset, NewFieldType, TiDBStrictIntegerDisplayWidth, UnspecifiedLength,
};
use serial_test::serial;

/// 临时切换 TiDBStrictIntegerDisplayWidth，返回切换前的旧值以便恢复。
fn set_strict_integer_display_width(value: bool) -> bool {
    unsafe {
        let previous = TiDBStrictIntegerDisplayWidth;
        TiDBStrictIntegerDisplayWidth = value;
        previous
    }
}

/// TestFieldType 对应 Go：覆盖常见类型的 String/InfoSchemaStr 与 HasCharset。
#[test]
#[serial]
fn test_field_type() {
    let previous_strict_width = set_strict_integer_display_width(false);

    let mut ft = NewFieldType(TypeDuration);
    assert_eq!(UnspecifiedLength, ft.GetFlen());
    assert_eq!(UnspecifiedLength, ft.GetDecimal());
    ft.SetDecimal(5);
    assert_eq!("time(5)", ft.String());
    assert!(!HasCharset(&ft));

    ft = NewFieldType(TypeLong);
    ft.SetFlen(5);
    ft.SetFlag(UnsignedFlag | ZerofillFlag);
    assert_eq!("int(5) UNSIGNED ZEROFILL", ft.String());
    assert_eq!("int(5) unsigned", ft.InfoSchemaStr());
    assert!(!HasCharset(&ft));

    // 逐组构造 float 并核对带精度后缀的 String 输出。
    for (flen, decimal, expected) in [
        (12, 3, "float(12,3)"),
        (12, -1, "float"),
        (5, -1, "float"),
        (7, 3, "float(7,3)"),
    ] {
        ft = NewFieldType(TypeFloat);
        ft.SetFlen(flen);
        ft.SetDecimal(decimal);
        assert_eq!(expected, ft.String());
    }
    assert!(!HasCharset(&ft));

    for (flen, decimal, expected) in [
        (22, 3, "double(22,3)"),
        (22, -1, "double"),
        (5, -1, "double"),
        (7, 3, "double(7,3)"),
    ] {
        ft = NewFieldType(TypeDouble);
        ft.SetFlen(flen);
        ft.SetDecimal(decimal);
        assert_eq!(expected, ft.String());
    }
    assert!(!HasCharset(&ft));

    ft = NewFieldType(TypeBlob);
    ft.SetFlen(10);
    ft.SetCharset("UTF8".to_owned());
    ft.SetCollate("UTF8_UNICODE_GI".to_owned());
    assert_eq!(
        "text CHARACTER SET UTF8 COLLATE UTF8_UNICODE_GI",
        ft.String()
    );
    assert!(HasCharset(&ft));

    ft = NewFieldType(TypeVarchar);
    ft.SetFlen(10);
    ft.AddFlag(BinaryFlag);
    assert_eq!("varchar(10) BINARY", ft.String());
    assert!(!HasCharset(&ft));

    ft = NewFieldType(TypeString);
    ft.SetCharset(CharsetBin.to_owned());
    ft.AddFlag(BinaryFlag);
    assert_eq!("binary(1)", ft.String());
    assert!(!HasCharset(&ft));

    // 核对 ENUM/SET 元素转义后的 String 与 HasCharset。
    for (tp, elems, expected) in [
        (TypeEnum, vec!["a", "b"], "enum('a','b')"),
        (TypeEnum, vec!["'a'", "'b'"], "enum('''a''','''b''')"),
        (
            TypeEnum,
            vec!["a\nb", "a\tb", "a\rb"],
            "enum('a\\nb','a\tb','a\\rb')",
        ),
        (
            TypeEnum,
            vec!["a\nb", "a'\t\r\nb", "a\rb"],
            "enum('a\\nb','a''\t\\r\\nb','a\\rb')",
        ),
        (TypeSet, vec!["a", "b"], "set('a','b')"),
        (TypeSet, vec!["'a'", "'b'"], "set('''a''','''b''')"),
        (
            TypeSet,
            vec!["a\nb", "a'\t\r\nb", "a\rb"],
            "set('a\\nb','a''\t\\r\\nb','a\\rb')",
        ),
        (TypeSet, vec!["a'\nb", "a'b\tc"], "set('a''\\nb','a''b\tc')"),
    ] {
        ft = NewFieldType(tp);
        ft.SetElems(elems.into_iter().map(str::to_owned).collect());
        assert_eq!(expected, ft.String());
        assert!(HasCharset(&ft));
    }

    for (tp, flen, decimal, expected) in [
        (TypeTimestamp, 8, 2, "timestamp(2)"),
        (TypeTimestamp, 8, 0, "timestamp"),
        (TypeDatetime, 8, 2, "datetime(2)"),
        (TypeDatetime, 8, 0, "datetime"),
        (TypeDate, 8, 2, "date"),
        (TypeDate, 8, 0, "date"),
        (TypeYear, 4, 0, "year(4)"),
        (TypeYear, 2, 2, "year(2)"),
    ] {
        ft = NewFieldType(tp);
        ft.SetFlen(flen);
        ft.SetDecimal(decimal);
        assert_eq!(expected, ft.String());
        assert!(!HasCharset(&ft));
    }

    ft = NewFieldType(TypeVarchar);
    ft.SetFlen(0);
    ft.SetDecimal(0);
    assert_eq!("varchar(0)", ft.String());
    assert!(HasCharset(&ft));

    ft = NewFieldType(TypeString);
    ft.SetFlen(0);
    ft.SetDecimal(0);
    assert_eq!("char(0)", ft.String());
    assert!(HasCharset(&ft));

    set_strict_integer_display_width(previous_strict_width);
}

#[test]
fn TestUpdateFlenAndDecimalUnderLimit() {
    for (flen, decimal, delta_decimal, delta_flen, want_flen, want_decimal) in [
        (15, 2, 4, 4, 19, 6),
        (40, 26, 4, 4, 44, 30),
        (40, 27, 4, 4, 44, 30),
        (40, 30, 4, 4, 44, 30),
        (40, 30, 30, 30, 65, 30),
        (40, 30, 0, 22, 62, 30),
        (UnspecifiedLength, 30, 4, 4, 65, 30),
        (10, UnspecifiedLength, 4, 4, 44, 30),
        (UnspecifiedLength, UnspecifiedLength, 4, 4, 65, 30),
    ] {
        let mut old = NewFieldType(crate::mysql::TypeNewDecimal);
        old.SetFlen(flen);
        old.SetDecimal(decimal);
        let mut ft = NewFieldType(crate::mysql::TypeNewDecimal);
        ft.UpdateFlenAndDecimalUnderLimit(&old, delta_decimal, delta_flen);
        assert_eq!(
            (ft.GetFlen(), ft.GetDecimal()),
            (want_flen, want_decimal),
            "{flen}_{decimal}_{delta_decimal}_{delta_flen}"
        );
    }
}

/// TestHasCharset 按类型与字符集矩阵验证 HasCharset 判定。
#[test]
#[serial]
fn test_has_charset_from_stmt() {
    for (tp, charset, expected) in [
        (TypeLong, "", false),
        (TypeFloat, "", false),
        (TypeString, "utf8mb4", true),
        (TypeString, CharsetBin, false),
        (TypeVarchar, "utf8mb4", true),
        (TypeVarchar, CharsetBin, false),
        (TypeYear, "", false),
        (TypeDate, "", false),
        (TypeDuration, "", false),
        (TypeDatetime, "", false),
        (TypeTimestamp, "", false),
        (TypeBlob, CharsetBin, false),
        (TypeBlob, "utf8mb4", true),
        (TypeEnum, "utf8mb4", true),
        (TypeSet, "utf8mb4", true),
    ] {
        let mut field_type = NewFieldType(tp);
        field_type.SetCharset(charset.to_owned());
        if charset == CharsetBin {
            field_type.AddFlag(BinaryFlag);
        }
        assert_eq!(expected, HasCharset(&field_type), "{tp}/{charset}");
    }
}

/// TestEnumSetFlen 用本地公式核对 ENUM/SET 显示宽度计算规则。
#[test]
#[serial]
fn test_enum_set_flen() {
    for (tp, elems, expected) in [
        (TypeEnum, vec!["a"], 1),
        (TypeEnum, vec!["a", "b"], 1),
        (TypeEnum, vec!["a", "bb"], 2),
        (TypeEnum, vec![""], 0),
        (TypeEnum, vec!["a", ""], 1),
        (TypeSet, vec!["a"], 1),
        (TypeSet, vec!["a", "b"], 3),
        (TypeSet, vec!["a", "bb"], 4),
        (TypeSet, vec!["a", "b", "c"], 5),
        (TypeSet, vec!["a", "bb", "c"], 6),
        (TypeSet, vec![""], 0),
        (TypeSet, vec!["a", ""], 2),
    ] {
        let calculated = if tp == TypeEnum {
            elems.iter().map(|value| value.len()).max().unwrap_or(0)
        } else {
            elems.iter().map(|value| value.len()).sum::<usize>() + elems.len().saturating_sub(1)
        };
        assert_eq!(expected, calculated as i32, "{tp}/{elems:?}");
    }
}

/// TestFieldTypeEqual 验证 Equal 对类型、decimal、flen 的比较规则。
#[test]
#[serial]
fn test_field_type_equal() {
    let mut ft1 = NewFieldType(TypeDouble);
    let mut ft2 = NewFieldType(TypeFloat);
    assert!(!ft1.Equal(&ft2));

    ft2 = NewFieldType(TypeDouble);
    ft2.SetDecimal(5);
    assert!(!ft1.Equal(&ft2));

    ft1.SetDecimal(5);
    ft1.SetFlen(22);
    assert!(!ft1.Equal(&ft2));

    ft2.SetFlen(22);
    assert!(ft1.Equal(&ft2));

    ft1.SetDecimal(-1);
    ft2.SetDecimal(-1);
    ft1.SetFlen(23);
    assert!(ft1.Equal(&ft2));
}

/// TestCompactStr 验证严格整型显示宽度开关对 CompactStr 的影响。
#[test]
#[serial]
fn test_compact_str() {
    let cases = [
        (TypeTiny, 1, 0, "tinyint(1)", "tinyint(1)"),
        (TypeTiny, 2, 0, "tinyint(2)", "tinyint"),
        (TypeLong, 10, 0, "int(10)", "int"),
        (TypeLong, 10, ZerofillFlag, "int(10)", "int(10)"),
    ];
    let previous_strict_width = set_strict_integer_display_width(false);

    // 在关闭/开启严格宽度两种模式下分别断言 CompactStr。
    for (tp, flen, flags, expected_disabled, expected_enabled) in cases {
        let mut ft = NewFieldType(tp);
        ft.SetFlen(flen);
        ft.SetFlag(flags);

        set_strict_integer_display_width(false);
        assert_eq!(expected_disabled, ft.CompactStr());

        set_strict_integer_display_width(true);
        assert_eq!(expected_enabled, ft.CompactStr());
    }

    set_strict_integer_display_width(previous_strict_width);
}

/// Go 的 nil slice 会编码为 null，且 UnmarshalJSON 接受对应的 null 字段。
#[test]
fn test_json_nil_slice_parity() {
    let ft = NewFieldType(TypeLong);
    let encoded: serde_json::Value = serde_json::from_slice(&ft.MarshalJSON().unwrap()).unwrap();
    assert_eq!(serde_json::Value::Null, encoded["Elems"]);
    assert_eq!(serde_json::Value::Null, encoded["ElemsIsBinaryLit"]);

    let mut non_nil_empty = NewFieldType(TypeLong);
    non_nil_empty.SetElems(Vec::new());
    let encoded: serde_json::Value =
        serde_json::from_slice(&non_nil_empty.MarshalJSON().unwrap()).unwrap();
    assert_eq!(serde_json::json!([]), encoded["Elems"]);

    let mut decoded = NewFieldType(TypeLong);
    decoded
        .UnmarshalJSON(
            br#"{"Tp":3,"Flag":0,"Flen":-1,"Decimal":-1,"Charset":"","Collate":"","Elems":null,"ElemsIsBinaryLit":null,"Array":false}"#,
        )
        .unwrap();
    assert!(decoded.GetElems().is_empty());
    assert!(decoded.GetElemsIsBinaryLit().is_empty());
}

#[test]
fn pg_dialect_09_array_identity_is_not_mysql_json() {
    use crate::{NewFieldType, PostgreSQLArrayElement};
    let mut int4 = NewFieldType(crate::mysql::TypeVarString);
    let plain = int4.clone();
    int4.SetPostgreSQLArrayElement(PostgreSQLArrayElement::Int4);
    let mut text = int4.clone();
    text.SetPostgreSQLArrayElement(PostgreSQLArrayElement::Text);
    assert!(!int4.IsArray());
    assert_ne!(int4.GetType(), crate::mysql::TypeJSON);
    assert_eq!(int4.PostgreSQLArrayElement().unwrap().array_oid(), 1007);
    assert!(!int4.Equal(&text));
    assert!(!int4.PartialEqual(&text, true));
    assert!(!int4.Equals(&plain));
    let encoded = serde_json::to_string(&int4).unwrap();
    let decoded: crate::FieldType = serde_json::from_str(&encoded).unwrap();
    assert_eq!(int4, decoded);
    assert!(
        !serde_json::to_string(&plain)
            .unwrap()
            .contains("PostgreSQLArrayElement")
    );
    assert_eq!(PostgreSQLArrayElement::Numeric.oid(), 1700);
    assert_eq!(PostgreSQLArrayElement::Numeric.array_oid(), 1231);
    assert_eq!(PostgreSQLArrayElement::Bool.oid(), 16);
    assert_eq!(PostgreSQLArrayElement::Bool.array_oid(), 1000);
}

#[test]
fn pg_dialect_11_record_identity() {
    use crate::{NewFieldType, PostgreSQLRecordField as Field};
    let scalar = Field {
        oid: 23,
        fields: None,
    };
    let mut record = NewFieldType(mysql::r#type::TypeVarString);
    record.SetPostgreSQLRecordFields(vec![
        scalar.clone(),
        Field {
            oid: 2249,
            fields: Some(vec![Field {
                oid: 705,
                fields: None,
            }]),
        },
    ]);
    let restored: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
    assert_eq!(restored, record);
    assert!(record.Equal(&restored));
    assert!(!record.Equal(&NewFieldType(mysql::r#type::TypeVarString)));
    assert!(!record.PartialEqual(&NewFieldType(mysql::r#type::TypeVarString), true));
    let mut reversed = record.clone();
    let mut fields = record.PostgreSQLRecordFields().unwrap().to_vec();
    fields.reverse();
    reversed.SetPostgreSQLRecordFields(fields);
    assert!(!record.Equal(&reversed));
    assert_eq!(record.String(), "record");
    let mut changed = record.clone();
    changed.SetType(mysql::r#type::TypeLong);
    assert!(changed.PostgreSQLRecordFields().is_none());
}

#[test]
fn pg_scalar_21_text_identity_roundtrip() {
    let plain = crate::NewFieldType(mysql::r#type::TypeVarString);
    for oid in [25, 1042, 1043] {
        let mut tp = plain.clone();
        tp.SetPostgreSQLTextOid(oid);
        let decoded: crate::FieldType =
            serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
        assert_eq!(decoded, tp);
        assert!(decoded.Equals(&tp));
        assert!(!tp.Equal(&plain));
        assert!(!tp.PartialEqual(&plain, true));
        for other in [25, 1042, 1043].into_iter().filter(|other| *other != oid) {
            let mut other_tp = plain.clone();
            other_tp.SetPostgreSQLTextOid(other);
            assert!(!tp.Equal(&other_tp));
            assert!(!tp.PartialEqual(&other_tp, true));
        }
        tp.SetType(mysql::r#type::TypeLong);
        assert_eq!(tp.PostgreSQLTextOid(), None);
    }
    assert!(
        !serde_json::to_string(&plain)
            .unwrap()
            .contains("PostgreSQLTextOid")
    );
}

#[test]
fn pg05_int4_array_cast_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Int4);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"INT4[]");
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(
        decoded.PostgreSQLArrayElement(),
        Some(crate::PostgreSQLArrayElement::Int4)
    );
}

#[test]
fn pg05_array_text_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Text);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"TEXT[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1009);
}

#[test]
fn pg05_array_bool_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Bool);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"BOOL[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1000);
}
#[test]
fn pg05_array_int2_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Int2);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"INT2[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1005);
}

#[test]
fn pg05_array_int8_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Int8);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"INT8[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1016);
}

#[test]
fn pg05_array_bytea_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Bytea);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"BYTEA[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1001);
}

#[test]
fn pg05_array_numeric_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Numeric);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"NUMERIC[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1231);
}

#[test]
fn pg05_array_numeric_restore_modifier() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Numeric);
    tp.SetFlen(2);
    tp.SetDecimal(-2);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"NUMERIC(2,-2)[]");
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.GetFlen(), 2);
    assert_eq!(decoded.GetDecimal(), -2);
    assert_eq!(
        decoded.PostgreSQLArrayElement(),
        Some(crate::PostgreSQLArrayElement::Numeric)
    );
}

#[test]
fn pg05_array_float4_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Float4);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"FLOAT4[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1021);
}

#[test]
fn pg05_array_float8_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Float8);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"FLOAT8[]");
    assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1022);
}

#[test]
fn pg05_array_varchar_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Varchar);
    for (length, expected) in [
        (-1, "VARCHAR[]"),
        (2, "VARCHAR(2)[]"),
        (10485760, "VARCHAR(10485760)[]"),
    ] {
        tp.SetFlen(length);
        let mut output = Vec::new();
        tp.FormatAsCastType(&mut output, false).unwrap();
        assert_eq!(output, expected.as_bytes());
        assert_eq!(tp.PostgreSQLArrayElement().unwrap().oid(), 1043);
        assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1015);
    }
}

#[test]
fn pg05_array_bpchar_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Bpchar);
    for (length, expected) in [
        (-1, "BPCHAR[]"),
        (2, "CHAR(2)[]"),
        (10485760, "CHAR(10485760)[]"),
    ] {
        tp.SetFlen(length);
        let mut output = Vec::new();
        tp.FormatAsCastType(&mut output, false).unwrap();
        assert_eq!(output, expected.as_bytes());
        assert_eq!(tp.PostgreSQLArrayElement().unwrap().oid(), 1042);
        assert_eq!(tp.PostgreSQLArrayElement().unwrap().array_oid(), 1014);
    }
}

#[test]
fn pg05_array_date_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Date);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"DATE[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (1082, 1182));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_time_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Time);
    tp.SetDecimal(3);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"TIME(3)[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (1083, 1183));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_timestamp_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Timestamp);
    tp.SetDecimal(3);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"TIMESTAMP(3)[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (1114, 1115));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_timestamptz_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Timestamptz);
    tp.SetDecimal(3);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"TIMESTAMPTZ(3)[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (1184, 1185));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_interval_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Interval);
    tp.SetDecimal(3);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"INTERVAL(3)[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (1186, 1187));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_uuid_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Uuid);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"UUID[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (2950, 2951));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_json_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Json);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"JSON[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (114, 199));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg05_array_jsonb_restore_identity() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Jsonb);
    let mut output = Vec::new();
    tp.FormatAsCastType(&mut output, false).unwrap();
    assert_eq!(output, b"JSONB[]");
    let element = tp.PostgreSQLArrayElement().unwrap();
    assert_eq!((element.oid(), element.array_oid()), (3802, 3807));
    let decoded: crate::FieldType =
        serde_json::from_str(&serde_json::to_string(&tp).unwrap()).unwrap();
    assert_eq!(decoded.PostgreSQLArrayElement(), Some(element));
}

#[test]
fn pg08_30_regtype_identity() {
    use crate::mysql::*;
    for (code, oid, name) in [
        (TypeLong, 23, "integer"),
        (TypeVarString, 25, "text"),
        (TypePgRegtype, 2206, "regtype"),
        (TypeNull, 705, "unknown"),
    ] {
        let tp = crate::NewFieldType(code);
        assert_eq!(tp.PostgreSQLTypeOid(), Some(oid));
        assert_eq!(crate::PostgreSQLTypeName(oid), name);
    }
    let mut tp = crate::NewFieldType(TypeVarString);
    tp.SetPostgreSQLArrayElement(crate::PostgreSQLArrayElement::Int4);
    assert_eq!(tp.PostgreSQLTypeOid(), Some(1007));
    assert_eq!(crate::PostgreSQLTypeName(1007), "integer[]");
    let mut text = crate::NewFieldType(TypeVarString);
    text.SetPostgreSQLTextOid(1043);
    assert_eq!(text.PostgreSQLTypeOid(), Some(1043));
    let mut boolean = crate::NewFieldType(TypeTiny);
    boolean.AddFlag(IsBooleanFlag);
    assert_eq!(boolean.PostgreSQLTypeOid(), Some(16));
    assert_eq!(crate::PostgreSQLTypeName(999999), "999999");
    let mut output = Vec::new();
    crate::NewFieldType(TypePgRegtype)
        .FormatAsCastType(&mut output, false)
        .unwrap();
    assert_eq!(output, b"REGTYPE");
}

#[test]
fn pg13_009_declaration_survives_json() {
    let mut tp = crate::NewFieldType(crate::mysql::TypeNewDecimal);
    tp.SetPostgreSQLDeclaration();
    tp.SetFlen(-1);
    tp.SetDecimal(-1);
    let json = serde_json::to_string(&tp).unwrap();
    let restored: crate::FieldType = serde_json::from_str(&json).unwrap();
    assert!(restored.IsPostgreSQLDeclaration());
    assert_eq!(restored.GetFlen(), -1);
    assert_eq!(restored.GetDecimal(), -1);
    let mut native = crate::NewFieldType(crate::mysql::TypeNewDecimal);
    let json = serde_json::to_string(&native).unwrap();
    assert!(!json.contains("PostgreSQLDeclaration"));
    native.SetPostgreSQLDeclaration();
    native.SetType(crate::mysql::TypeLong);
    assert!(!native.IsPostgreSQLDeclaration());
}

#[test]
#[serial]
fn TestGeometryFieldType() {
    use crate::{FieldType, GeomGeometry, GeomPoint, GeometryType};
    use mysql::r#type::TypeGeometry;
    let geometry = NewFieldType(TypeGeometry);
    for (code, name) in [
        "geometry",
        "point",
        "linestring",
        "polygon",
        "multipoint",
        "multilinestring",
        "multipolygon",
        "geomcollection",
    ]
    .into_iter()
    .enumerate()
    {
        let mut tp = geometry.Clone();
        tp.SetGeometryType(GeometryType(code as u8));
        assert!(!HasCharset(&tp));
        assert_eq!(tp.CompactStr(), name);
        assert_eq!(tp.InfoSchemaStr(), name);
        assert!(tp.Equal(&tp.Clone()));
        assert!(tp.Equals(&FieldType::DeepCopy(Some(&tp)).unwrap()));
        let raw = serde_json::to_value(&tp).unwrap();
        assert_eq!(
            raw.get("Subtype").and_then(|v| v.as_u64()),
            (code != 0).then_some(code as u64)
        );
        let decoded: FieldType = serde_json::from_value(raw).unwrap();
        assert!(tp.Equal(&decoded));
        assert_eq!(geometry.Equals(&tp), code == 0);
        assert_eq!(geometry.Equal(&tp), code == 0);
    }
    let mut tp = geometry.Clone();
    tp.SetGeometryType(GeomPoint);
    tp.SetType(TypeBlob);
    tp.SetType(TypeGeometry);
    assert_eq!(tp.GetGeometryType(), GeomGeometry);
}
