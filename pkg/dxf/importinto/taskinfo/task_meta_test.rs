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

use super::TaskMeta;

#[test]
fn TestTaskMetaCompatibility() {
    let legacy = br#"{"JobID":5,"Plan":{"DBName":"db"},"Stmt":"import","Summary":{},"EligibleInstances":null,"ChunkMap":null,"prepared_meta_external_path":"p"}"#;
    let meta = TaskMeta::Unmarshal(legacy).unwrap();
    assert_eq!(meta.JobID, 5);
    assert_eq!(meta.Plan.DBName, "db");
    assert_eq!(meta.PreparedMetaExternalPath, "p");
    let actual: serde_json::Value = serde_json::from_slice(&meta.Marshal().unwrap()).unwrap();
    let expected: serde_json::Value = serde_json::from_slice(legacy).unwrap();
    for key in expected.as_object().unwrap().keys() {
        assert!(actual.get(key).is_some(), "{key}");
        if key != "Plan" && key != "Summary" {
            assert_eq!(actual[key], expected[key], "{key}");
        }
    }
    let rust = TaskMeta::Unmarshal(br#"{"job_id":5,"plan":{"db_name":"db"},"stmt":"import","summary":{},"eligible_instances":[],"chunk_map":{}}"#).unwrap();
    assert_eq!(rust.JobID, meta.JobID);
    assert_eq!(rust.Plan.DBName, meta.Plan.DBName);
    assert_eq!(rust.Stmt, meta.Stmt);
}
