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
