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

use crate::import_into_query::{PrepareImportQueryPlan, RunsQueryOnWorker};

#[test]
fn test_import_query_plan_execution() {
    assert!(RunsQueryOnWorker(true, true));
    assert!(!RunsQueryOnWorker(true, false));

    let mut plan = astersql_executor_importer::Plan {
        CloudStorageURI: "s3://bucket/prefix".into(),
        ..Default::default()
    };
    let source = astersql_executor_importer::QuerySource {
        ReadTS: 42,
        SchemaVersion: 7,
        EncodeTimestamp: 123,
        Tables: Vec::new(),
        SessionStates: Default::default(),
        InMViewMaintenance: true,
    };
    PrepareImportQueryPlan(&mut plan, source, 8).unwrap();
    assert_eq!(plan.MaxNodeCnt, 1);
    assert_eq!(plan.ThreadCnt, 8);
    assert_eq!(plan.QuerySource.as_ref().unwrap().ReadTS, 42);
}

#[test]
fn import_query_requires_mv_maintenance_and_global_sort() {
    let source = || astersql_executor_importer::QuerySource {
        ReadTS: 1,
        SchemaVersion: 1,
        EncodeTimestamp: 1,
        Tables: Vec::new(),
        SessionStates: Default::default(),
        InMViewMaintenance: false,
    };
    let mut plan = astersql_executor_importer::Plan::default();
    assert!(PrepareImportQueryPlan(&mut plan, source(), 1).is_err());
    let mut query = source();
    query.InMViewMaintenance = true;
    assert!(PrepareImportQueryPlan(&mut plan, query, 1).is_err());
}
