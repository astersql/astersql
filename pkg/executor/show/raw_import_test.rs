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
use adapter::ExecExecutor;
use astersql_types::time::{FromDate, NewTime};

#[test]
fn raw_import_stats_preserve_progress_time_and_summary() {
    assert_eq!(StatusPending, proto::TaskStatePending);
    assert_eq!(StatusRunning, importer::JobStatusRunning);
    assert_eq!(StatusFinished, importer::JobStatusFinished);
    assert_eq!(StatusAwaitingResolution, proto::TaskStateAwaitingResolution);
    for (step, name) in [
        (proto::StepInit, StepInit),
        (proto::ImportStepPostProcess, StepPostProcess),
        (proto::ImportStepCollectConflicts, StepCollectConflicts),
        (proto::ImportStepConflictResolution, StepConflictResolution),
    ] {
        assert_eq!(proto::Step2Str(proto::ImportInto, step), name)
    }
    let time = |year| NewTime(FromDate(year, 1, 1, 0, 0, 0, 0), 12, 0);
    let mut job = importer::JobInfo {
        ID: 1,
        GroupKey: "g1".into(),
        TableSchema: "test".into(),
        TableName: "t".into(),
        TableID: 42,
        Status: "running".into(),
        Step: "importing".into(),
        SourceFileSize: 123,
        CreatedBy: "u@h".into(),
        CreateTime: time(2024),
        ..Default::default()
    };
    job.Parameters.FileLocation = "s3://bucket/prefix".into();
    let mut runtime = RuntimeInfo {
        ImportRows: 10,
        Step: proto::ImportStepImport,
        Processed: 50,
        Total: 100,
        Speed: 10,
        UpdateTime: Some(time(2025)),
        ..Default::default()
    };
    let stats = build_stats(&job, Some(&runtime), chrono_tz::UTC).unwrap();
    assert_eq!(stats.CreateTimeUnix, 1704067200);
    assert_eq!(stats.UpdateTimeUnix, 1735689600);
    assert_eq!(stats.TargetTable, "`test`.`t`");
    assert_eq!(stats.DataSource, job.Parameters.FileLocation);
    assert_eq!(stats.ImportedRows, Some(10));
    assert!(!stats.IsCompleted());
    let step = stats.CurrentStep.unwrap();
    assert_eq!(
        (
            step.ProcessedBytes,
            step.TotalBytes,
            step.SpeedBytesPerSec,
            step.RemainingSeconds
        ),
        (50, 100, 10, Some(5))
    );
    let local = build_stats(&job, Some(&runtime), chrono_tz::Asia::Tokyo).unwrap();
    assert_eq!(
        (local.CreateTimeUnix, local.UpdateTimeUnix),
        (1704034800, 1735657200)
    );
    runtime.Step = proto::ImportStepConflictResolution;
    runtime.Status = StatusAwaitingResolution;
    runtime.ErrorMsg = "resolve".into();
    let s = build_stats(&job, Some(&runtime), chrono_tz::UTC).unwrap();
    assert_eq!(s.StatusCategory, "attention_needed");
    assert!(s.Error.unwrap().UserActionRequired);
    let step = s.CurrentStep.unwrap();
    assert_eq!(
        (
            step.ProcessedBytes,
            step.ProcessedConflicts,
            step.TotalConflicts,
            step.SpeedConflictsPerSec
        ),
        (0, 50, 100, 10)
    );
    job.Status = "finished".into();
    job.EndTime = time(2025);
    job.Summary = Some(Box::new(importer::Summary {
        ImportedRows: 99,
        EncodeSummary: importer::StepSummary {
            Bytes: 10,
            RowCnt: 5,
        },
        CollectConflictsSummary: importer::StepSummary {
            Bytes: 20,
            RowCnt: 3,
        },
        ..Default::default()
    }));
    let s = build_stats(&job, None, chrono_tz::UTC).unwrap();
    assert!(s.IsCompleted());
    assert_eq!(s.ImportedRows, Some(99));
    assert!(s.CurrentStep.is_none());
    assert_eq!(s.UpdateTimeUnix, 1735689600);
    let steps = s.Summary.unwrap().Steps;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].Name, "encode");
    assert_eq!(steps[1].InputConflicts, 3);
    assert_eq!(steps[1].InputBytes, 0);
    for (status, message, expected) in [
        ("failed", "", true),
        ("cancelled", "", true),
        ("running", "warn", true),
        ("pending", "", false),
        ("finished", "", false),
    ] {
        job.Status = status.into();
        job.ErrorMessage = message.into();
        let s = build_stats(&job, None, chrono_tz::UTC).unwrap();
        assert_eq!(s.Error.is_some(), expected);
    }
}

#[test]
fn raw_plan_emits_nullable_group_and_precise_binary_json() {
    let show = ShowContents {
        Tp: ShowKind::ImportJobs,
        RawImportJob: true,
        ImportJobID: Some(9),
        ..Default::default()
    };
    let plan = RawImportPlan::from_show(&show, "u".into(), false, 1).unwrap();
    assert_eq!(plan.job_id, Some(9));
    let mut exec = plan.executor();
    let job = importer::JobInfo {
        ID: 9,
        Status: "pending".into(),
        TableID: 9007199254740993,
        ..Default::default()
    };
    exec.rows = Some(vec![raw_row(&job, None).unwrap()].into_iter());
    let mut out = exec.NewChunk();
    exec.Next(&mut out).unwrap();
    let row = out.GetRow(0);
    assert_eq!(row.GetInt64(0), 9);
    assert!(row.IsNull(1));
    let json: serde_json::Value = serde_json::from_str(&row.GetJSON(2).String()).unwrap();
    assert_eq!(json["table_id"], job.TableID);
    assert_eq!(json["version"], 1);
    for key in [
        "job_id",
        "group_key",
        "error_message",
        "terminal",
        "imported_rows",
    ] {
        assert!(json.get(key).is_none())
    }
    exec.Next(&mut out).unwrap();
    assert_eq!(out.NumRows(), 0);
}
