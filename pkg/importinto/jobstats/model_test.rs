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

use super::*;
#[test]
fn classification_and_conflict_units() {
    for (status, expected) in [
        ("pending", "pending"),
        ("running", "running"),
        ("finished", "terminal"),
        ("failed", "terminal"),
        ("cancelled", "terminal"),
        ("awaiting-resolution", "attention_needed"),
        ("future", "unknown"),
    ] {
        assert_eq!(ClassifyStatus(status), expected);
    }
    assert!(
        RawStats {
            Status: "future".into(),
            StatusCategory: "terminal".into(),
            ..Default::default()
        }
        .IsCompleted()
    );
    for name in ["collect-conflicts", "conflict-resolution"] {
        assert!(IsConflictStep(name))
    }
    for name in ["init", "import", "post-process", "future", ""] {
        assert!(!IsConflictStep(name))
    }
}
#[test]
fn raw_stats_omit_identity_but_keep_present_zeroes() {
    let s = RawStats {
        Version: 1,
        JobID: 9,
        GroupKey: "g".into(),
        ImportedRows: Some(0),
        CurrentStep: Some(RawStepStats {
            RemainingSeconds: Some(0),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(s).unwrap(),
        serde_json::json!({"version":1,"imported_rows":0,"current_step":{"remaining_seconds":0}})
    );
}
