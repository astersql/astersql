// Copyright 2026 AsterSQL.

#[test]
fn test_errcode_commit_0a914c5() {
    use crate::{errcode::*, errname::MySQLErrName};
    assert_eq!(ErrMVAdvisoryLockConflict, 8182);
    assert_eq!(ErrMVRefreshLogBaselineChanged, 8183);
    assert_eq!(
        MySQLErrName[&8182].Raw,
        "materialized view advisory lock conflict: %s"
    );
    assert_eq!(
        MySQLErrName[&8183].Raw,
        "refresh materialized view %s.%s fast: input log baseline has changed; run COMPLETE refresh to rebuild it"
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

#[test]
fn test_errcode_commit_2a6eb11() {
    use crate::{errcode::ErrMaintenanceMode, errname::MySQLErrName};
    assert_eq!(ErrMaintenanceMode, 8277);
    assert_eq!(
        MySQLErrName[&8277].Raw,
        "During the maintenance window, %s is currently unavailable. It will be available after maintenance finishes"
    );
}
