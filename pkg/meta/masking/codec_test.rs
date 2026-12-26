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
fn audit_wall_clock_in_dst_gap_is_utc() {
    let mut row = [
        "1",
        "p",
        "test",
        "t",
        "2",
        "c",
        "1",
        "MASK_NULL(c)",
        " enabled ",
        "MASK_NULL",
        "ctas,none, UPDATE_SELECT,ctas",
        "2026-03-08 02:30:00.123456",
        "2026-03-08 02:30:00.123456",
        "root",
    ]
    .map(str::to_owned);
    let policy = decode(&row).unwrap();
    assert_eq!(
        policy.CreatedAt.to_rfc3339(),
        "2026-03-08T02:30:00.123456+00:00"
    );
    assert_eq!(policy.CreatedAt, policy.UpdatedAt);
    assert_eq!(restrict_string(policy.RestrictOps), "UPDATE_SELECT,CTAS");
    row[9] = "future".into();
    row[11].clear();
    assert_eq!(decode(&row).unwrap().MaskingType, "CUSTOM");
    row[10] = "other".into();
    assert!(decode(&row).unwrap_err().contains("restrict option"));
    row[8] = "bad".into();
    assert!(decode(&row).unwrap_err().contains("status"));
}
