// Copyright 2026 AsterSQL.

// 匿名预留错误码的逐提交回归测试。
//
// 匿名 `const _` 无法通过公开 API 读取，因此直接检查与 Rust 模块同编译单元的源码，
// 同时验证本提交只预留编号、没有提前导出后继提交才会引入的具名常量。

const ERR_CODE_SRC: &str = include_str!("errcode.rs");

#[test]
fn test_errcode_commit_2905f2b() {
    assert!(
        ERR_CODE_SRC.contains("const _: u16 = 8182; // reserved for ErrMVAdvisoryLockConflict"),
        "8182 must remain reserved for ErrMVAdvisoryLockConflict"
    );
    assert!(
        ERR_CODE_SRC
            .contains("const _: u16 = 8183; // reserved for ErrMVRefreshLogBaselineChanged"),
        "8183 must remain reserved for ErrMVRefreshLogBaselineChanged"
    );
    assert!(
        !ERR_CODE_SRC.contains("pub const ErrMVAdvisoryLockConflict"),
        "the reservation commit must not export ErrMVAdvisoryLockConflict"
    );
    assert!(
        !ERR_CODE_SRC.contains("pub const ErrMVRefreshLogBaselineChanged"),
        "the reservation commit must not export ErrMVRefreshLogBaselineChanged"
    );
}

#[test]
fn schema_read_only_protocol_errors() {
    use crate::{errcode::*, errname::MySQLErrName};
    for (code, expected) in [
        (ErrAccessSysDBRejected, 3552),
        (ErrSchemaInReadOnlyMode, 3989),
    ] {
        assert_eq!(code, expected);
        assert!(MySQLErrName.contains_key(&code));
    }
}
