// Copyright 2026 AsterSQL.

use super::compiler::{CompilerPreparedStatement, CompilerStatementView, StatementDatabaseView};

fn prepared() -> CompilerPreparedStatement {
    CompilerPreparedStatement {
        cache: Box::default(),
        statementView: CompilerStatementView {
            statementType: "Execute".to_owned(),
            databases: StatementDatabaseView::Other,
        },
    }
}

#[test]
fn prepared_cache_is_attached_only_when_point_get_reuse_succeeds() {
    assert!(super::compiler::preparedCacheForExec(Some(prepared()), false).is_none());
    assert!(super::compiler::preparedCacheForExec(Some(prepared()), true).is_some());
    assert!(super::compiler::preparedCacheForExec(None, true).is_none());
}

/// Go `TestCompilePanicSQLRedaction`: recovered-panic diagnostics must use the
/// session's complete OFF/ON/MARKER mode rather than a boolean shortcut.
#[test]
#[allow(non_snake_case)]
fn TestCompilePanicSQLRedaction() {
    let sql = "SELECT 'compile-secret', 12345";
    for (mode, expected) in [
        ("OFF", sql),
        ("ON", "select ..."),
        ("MARKER", "select ‹compile-secret› , ‹12345›"),
    ] {
        let rendered = super::compiler::compilePanicSQL(sql, mode);
        assert_eq!(rendered, expected, "mode={mode}");
        if mode != "OFF" {
            assert_ne!(rendered, sql);
        }
    }
}
