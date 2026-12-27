// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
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

use crate::{errors, exeerrors::ErrTruncateWrongInsertValue};

#[test]
fn TestTruncateWrongInsertValueRedaction() {
    struct RestoreMode(&'static str);

    impl Drop for RestoreMode {
        fn drop(&mut self) {
            errors::RedactLogEnabled.Store(self.0);
        }
    }

    let _restore = RestoreMode(errors::RedactLogEnabled.Load());
    for (mode, want_value) in [
        (errors::RedactLogDisable, "test-value"),
        (errors::RedactLogEnable, "?"),
        (errors::RedactLogMarker, "‹test-value›"),
    ] {
        errors::RedactLogEnabled.Store(mode);
        let err = ErrTruncateWrongInsertValue.FastGenByArgs(&[
            "datetime".into(),
            "test-value".into(),
            "d".into(),
            2.into(),
        ]);
        assert_eq!(
            err.to_string(),
            format!("[table:1292]Incorrect datetime value: '{want_value}' for column 'd' at row 2"),
            "mode={mode}"
        );
    }
}

#[test]
fn test_errors_commit_0a914c5() {
    use crate::exeerrors::{ErrMVAdvisoryLockConflict, ErrMVRefreshLogBaselineChanged};
    let lock = ErrMVAdvisoryLockConflict.FastGenByArgs(&["busy".into()]);
    assert!(ErrMVAdvisoryLockConflict.Equal(Some(&lock)));
    assert_eq!(
        lock.to_string(),
        "[executor:8182]materialized view advisory lock conflict: busy"
    );
    let changed = ErrMVRefreshLogBaselineChanged.FastGenByArgs(&["test".into(), "mv".into()]);
    assert!(ErrMVRefreshLogBaselineChanged.Equal(Some(&changed)));
    assert!(!ErrMVAdvisoryLockConflict.Equal(Some(&changed)));
    assert_eq!(
        changed.to_string(),
        "[executor:8183]refresh materialized view test.mv fast: input log baseline has changed; run COMPLETE refresh to rebuild it"
    );
}

#[test]
fn test_errors_commit_2a6eb11() {
    use crate::exeerrors::ErrMaintenanceMode;
    for operation in ["DDL", "IMPORT INTO"] {
        let error = ErrMaintenanceMode.FastGenByArgs(&[operation.into()]);
        assert!(ErrMaintenanceMode.Equal(Some(&error)));
        assert_eq!(
            error.to_string(),
            format!("[executor:8277]During the maintenance window, {operation} is currently unavailable. It will be available after maintenance finishes")
        );
    }
}
