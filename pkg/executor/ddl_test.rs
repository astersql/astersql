// Copyright 2026 AsterSQL.

use astersql_ddl::foreign_key::RecoverTableForeignKeyError;
use astersql_meta_model::{FKInfo, FKVersion1, TableInfo};

fn table_with_parent(name: &str, parent_schema: &str, parent_table: &str) -> TableInfo {
    TableInfo {
        ID: 42,
        Name: astersql_meta_model::ast::NewCIStr(name),
        ForeignKeys: vec![FKInfo {
            RefSchema: astersql_meta_model::ast::NewCIStr(parent_schema),
            RefTable: astersql_meta_model::ast::NewCIStr(parent_table),
            Version: FKVersion1,
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn test_execute_flashback_table_commit_b1322c5() {
    let original = table_with_parent("tree", "test", "tree");
    let restored = super::ddl::prepare_flashback_table_foreign_keys(
        std::iter::empty::<(&str, &TableInfo)>(),
        "test",
        &original,
        Some("restored_tree"),
    )
    .unwrap();

    assert_eq!(original.Name.L, "tree");
    assert_eq!(original.ForeignKeys[0].RefTable.L, "tree");
    assert_eq!(restored.Name.L, "restored_tree");
    assert_eq!(restored.ForeignKeys[0].RefTable.L, "restored_tree");

    let external = table_with_parent("child", "test", "parent");
    assert!(matches!(
        super::ddl::prepare_flashback_table_foreign_keys(
            std::iter::empty::<(&str, &TableInfo)>(),
            "test",
            &external,
            Some("parent"),
        ),
        Err(RecoverTableForeignKeyError::ExternalEndpoint)
    ));
}

#[test]
fn test_execute_recover_table_commit_61709c5() {
    use super::ddl::{
        check_flashback_table_materialized_view as check, flashback_database_snapshot as snapshot,
    };
    for kind in [
        "materialized view table",
        "materialized view log table",
        "materialized view shadow table",
    ] {
        let mut t = TableInfo::default();
        t.Name = astersql_meta_model::ast::NewCIStr("$mlog$base");
        check(&t).unwrap();
        match kind {
            "materialized view table" => t.MaterializedView = Some(Default::default()),
            "materialized view log table" => t.MaterializedViewLog = Some(Default::default()),
            _ => t.MaterializedViewShadow = Some(Default::default()),
        }
        assert_eq!(
            check(&t).unwrap_err(),
            format!("[ddl:8200]Unsupported FLASHBACK TABLE on {kind}")
        );
    }
    let diff = br#"{"version":4,"type":2,"schema_id":6}"#;
    assert_eq!(
        snapshot(6, 4, 100, 150, |key, ts| {
            assert_eq!(
                key.0,
                astersql_meta::transaction_meta_string_key(b"Diff:4").0
            );
            assert_eq!(ts, 150);
            Ok((diff.to_vec(), 141))
        })
        .unwrap(),
        140
    );
    assert!(
        snapshot(6, 0, 100, 150, |_, _| panic!())
            .unwrap_err()
            .contains("no final schema version")
    );
    for (id, version, bytes) in [
        (7, 4, diff.as_slice()),
        (6, 5, diff.as_slice()),
        (6, 4, br#"{"version":4,"type":1,"schema_id":6}"#.as_slice()),
        (6, 4, &[][..]),
    ] {
        assert!(
            snapshot(id, version, 100, 150, |_, _| Ok((bytes.to_vec(), 141)))
                .unwrap_err()
                .contains("missing or inconsistent")
        );
    }
    assert!(
        snapshot(6, 4, 100, 150, |_, _| Ok((diff.to_vec(), 100)))
            .unwrap_err()
            .contains("invalid drop commit")
    );
    assert!(
        snapshot(6, 4, 100, 150, |_, _| Err("storage".into()))
            .unwrap_err()
            .contains("cannot determine")
    );
}
