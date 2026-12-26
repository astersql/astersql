// Copyright 2026 AsterSQL.
// Copyright 2019 PingCAP, Inc.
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

use super::{PrecheckBoundary, services};
use crate::*;
use astersql_planner_core_operator_physicalop::MetadataTableAdapter;
use std::sync::Arc;

#[path = "input_test_support.rs"]
mod input_support;

#[test]
fn test_build_query_import_plan() {
    let (domain, submit) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    for sql in [
        "use test",
        "create table src(a int, b int)",
        "create table dst(a int, c bigint)",
        "create table src_other(a int, b int)",
        "create sequence src_seq",
    ] {
        submit.execute(sql).unwrap();
    }
    submit.SetInMViewMaintenance(true);
    let pool = astersql_session::runtime::system_session::SystemSessionPool::new(domain.clone());
    let mut checks = PrecheckBoundary {
        session: pool.acquire().unwrap(),
        calls: vec![],
    };
    checks.session.query("CREATE TABLE IF NOT EXISTS mysql.tidb_import_jobs (table_schema varchar(64), table_name varchar(64), status varchar(64))").unwrap();
    let dst = domain.table_by_name("test", "dst").unwrap();
    let src = domain.table_by_name("test", "src").unwrap();
    let other = domain.table_by_name("test", "src_other").unwrap();
    let seq = domain.table_by_name("test", "src_seq").unwrap();
    let mut req = QueryImportRequest {
        SQL: "import into test.dst from (select a, count(1) c from test.src group by a) with disable_precheck, thread=2, disk_quota='1GiB'".into(),
        DBName: "test".into(),
        DBID: dst.DBID,
        Table: Arc::new(MetadataTableAdapter::New(&dst)),
        SourceTableIDs: vec![src.ID],
    };
    let before = domain
        .storage()
        .with_storage(|s| s.CurrentVersion("global"))
        .unwrap()
        .Ver;
    let build = |req: &QueryImportRequest, checks: &mut PrecheckBoundary| {
        domain.storage().with_storage(|store| {
            BuildQueryImportPlan(
                &Default::default(),
                &input_support::TestSession("s3://query-import-sort"),
                store,
                req,
                services(),
                checks,
                || {
                    let (mut states, maintenance) = submit
                        .CaptureQueryImportStates()
                        .map_err(|e| e.to_string())?;
                    states.ResourceGroupName = "rg1".into();
                    Ok((states, maintenance))
                },
            )
        })
    };
    let plan = build(&req, &mut checks).unwrap();
    submit.CheckCanMigrateStates().unwrap();
    assert_eq!(checks.calls.last(), Some(&"sort"));
    assert_eq!(plan.TableInfo.unwrap().ID, dst.ID);
    assert!(plan.DisablePrecheck);
    assert_eq!((plan.MaxNodeCnt, plan.ThreadCnt), (1, 8));
    assert!(!plan.IsRaftKV2);
    let q = plan.QuerySource.unwrap();
    assert!(q.InMViewMaintenance && q.ReadTS >= before);
    assert_eq!(q.SessionStates.ResourceGroupName, "rg1");
    assert_eq!(
        q.Tables,
        vec![SourceTable {
            DBID: dst.DBID,
            ID: src.ID,
            Revision: src.Revision
        }]
    );
    req.SQL = "import into test.dst from (select a,b from test.src_other union all select a,b from test.src) with disable_precheck".into();
    req.SourceTableIDs = vec![other.ID, src.ID, other.ID];
    let q = build(&req, &mut checks).unwrap().QuerySource.unwrap();
    assert_eq!(
        q.Tables.iter().map(|t| t.ID).collect::<Vec<_>>(),
        req.SourceTableIDs
    );
    // A SELECT that cannot bind must still prepare without a logical plan.
    req.SQL =
        "import into test.dst from (select missing_column from test.src) with disable_precheck"
            .into();
    build(&req, &mut checks).unwrap();
    checks.calls.clear();
    req.SourceTableIDs[1] = 1 << 40;
    assert!(
        build(&req, &mut checks)
            .err()
            .unwrap()
            .contains("source table 1099511627776 not found")
    );
    for (i, name) in ["tables", "cluster_processlist"].iter().enumerate() {
        req.SQL = format!(
            "import into test.dst from (select * from information_schema.{name}) with disable_precheck"
        );
        req.SourceTableIDs = vec![
            1 << 40,
            astersql_meta_autoid::SYSTEM_SCHEMA_ID_FLAG | (i as i64 + 1),
        ];
        assert!(
            build(&req, &mut checks)
                .err()
                .unwrap()
                .contains("virtual source tables in IMPORT INTO FROM SELECT")
        );
    }
    for (id, query) in [
        (seq.ID, "select a,b from test.src"),
        (src.ID, "select nextval(src_seq), 1"),
    ] {
        req.SQL = format!("import into test.dst from ({query}) with disable_precheck");
        req.SourceTableIDs = vec![id];
        assert!(
            build(&req, &mut checks)
                .err()
                .unwrap()
                .contains("sequences")
        );
    }
    assert!(checks.calls.is_empty());
}
