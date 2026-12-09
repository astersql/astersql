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
