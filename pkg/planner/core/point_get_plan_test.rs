// Copyright 2026 AsterSQL.

use crate::planbuilder::{ColumnInfo, TableInfo, Value};
use crate::point_get_plan::{
    FastField, FastPlan, FastQuery, Predicate, TryFastPlan, index_hint_targets_point_table,
};
use crate::task::{FieldType, TypeCode};

fn int_primary_key_table() -> TableInfo {
    TableInfo {
        id: 1,
        db: "test".into(),
        name: "t".into(),
        columns: vec![ColumnInfo {
            id: 1,
            name: "id".into(),
            offset: 0,
            field_type: FieldType {
                code: TypeCode::Int,
                flen: 11,
                decimal: 0,
                unsigned: false,
            },
            generated: false,
            stored: false,
            hidden: false,
            primary_key: true,
        }],
        indices: Vec::new(),
        partitions: Vec::new(),
        common_handle: false,
        pk_is_handle: true,
        temporary: false,
    }
}

#[test]
fn primary_key_in_uses_converted_handle_values_like_go() {
    let query = FastQuery {
        table: int_primary_key_table(),
        alias: None,
        fields: vec![FastField {
            column: "id".into(),
            alias: None,
            row_checksum: false,
        }],
        predicates: vec![Predicate::In(
            "id".into(),
            vec![Value::String("1".into()), Value::String("2".into())],
        )],
        lock: None,
        order_desc: false,
        limit: None,
        index_hints: Vec::new(),
        ignore_index_hints: Vec::new(),
    };

    let Some(FastPlan::Batch(plan)) = TryFastPlan(&query, true, 50_000) else {
        panic!("convertible primary-key IN values should use BatchPointGet");
    };
    assert!(matches!(
        plan.handles.as_slice(),
        [Value::Int(1), Value::Int(2)]
    ));
}

#[test]
fn null_safe_equality_does_not_enter_go_eq_only_fast_path() {
    let query = FastQuery {
        table: int_primary_key_table(),
        alias: None,
        fields: vec![FastField {
            column: "id".into(),
            alias: None,
            row_checksum: false,
        }],
        predicates: vec![Predicate::NullSafeEq("id".into(), Value::Int(1))],
        lock: None,
        order_desc: false,
        limit: None,
        index_hints: Vec::new(),
        ignore_index_hints: Vec::new(),
    };

    assert!(TryFastPlan(&query, true, 50_000).is_none());
}

#[test]
fn test_new_batch_point_get_plan_commit_ae5be69() {
    let mut table = int_primary_key_table();
    table.db = "hintdb1".into();
    table.pk_is_handle = false;
    table.indices.push(crate::planbuilder::IndexMeta {
        id: 2,
        name: "uid".into(),
        columns: vec![0],
        prefix_lengths: vec![],
        unique: true,
        global: false,
        invisible: false,
        multi_valued: false,
        vector: false,
    });
    let mut query = FastQuery {
        table,
        alias: Some("x".into()),
        fields: vec![FastField {
            column: "id".into(),
            alias: None,
            row_checksum: false,
        }],
        predicates: vec![Predicate::In(
            "id".into(),
            vec![Value::Int(1), Value::Int(2)],
        )],
        lock: None,
        order_desc: false,
        limit: None,
        index_hints: vec![],
        ignore_index_hints: vec![],
    };
    for (hint_db, hint_alias, applies) in [
        ("", "X", true),
        ("HintDB1", "x", true),
        ("*", "x", true),
        ("test", "x", false),
        ("", "t", false),
    ] {
        let hint_table = crate::ast::HintTable {
            DBName: crate::ast::NewCIStr(hint_db),
            TableName: crate::ast::NewCIStr(hint_alias),
            ..Default::default()
        };
        let matches = index_hint_targets_point_table(&hint_table, &query.table.db, "x");
        assert_eq!(matches, applies);
        query.ignore_index_hints = if matches { vec!["uid".into()] } else { vec![] };
        for predicate in [
            Predicate::Eq("id".into(), Value::Int(1)),
            Predicate::In("id".into(), vec![Value::Int(1), Value::Int(2)]),
        ] {
            let batch = matches!(predicate, Predicate::In(..));
            query.predicates = vec![predicate];
            let plan = TryFastPlan(&query, true, 50_000);
            if applies {
                assert!(plan.is_none(), "{hint_db}.{hint_alias}: {plan:?}");
            } else if batch {
                assert!(matches!(plan, Some(FastPlan::Batch(_))), "{plan:?}");
            } else {
                assert!(matches!(plan, Some(FastPlan::Point(_))), "{plan:?}");
            }
        }
    }
}
