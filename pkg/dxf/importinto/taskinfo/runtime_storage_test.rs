// Copyright 2026 AsterSQL.

use crate::taskinfo::*;
use astersql_dxf_framework_proto as proto;
use astersql_dxf_framework_storage as storage;
use astersql_errors as errors;
use std::sync::Arc;
use std::time::SystemTime;

struct NoUpdateProvider;

struct EmptyErrorProvider;

impl crate::taskinfo::RuntimeInfoProvider for EmptyErrorProvider {
    fn GetTaskRuntime(
        &self,
        _task_key: &str,
    ) -> Result<crate::taskinfo::TaskRuntimeSnapshot, errors::SharedError> {
        Ok(crate::taskinfo::TaskRuntimeSnapshot {
            State: proto::TaskStateFailed,
            Step: proto::ImportStepImport,
            Meta: crate::proto::TaskMeta::default().Marshal()?,
            ErrorMessage: Some(String::new()),
            Subtasks: vec![crate::taskinfo::SubtaskRuntimeSummary {
                Processed: 5,
                RowCount: 2,
                Speed: 1,
                UpdateTime: SystemTime::UNIX_EPOCH,
            }],
        })
    }
    fn GetJobLastUpdateTime(
        &self,
        _task_key: &str,
    ) -> Result<Option<SystemTime>, errors::SharedError> {
        Ok(None)
    }
}

impl crate::taskinfo::RuntimeInfoProvider for NoUpdateProvider {
    fn GetTaskRuntime(
        &self,
        _task_key: &str,
    ) -> Result<crate::taskinfo::TaskRuntimeSnapshot, errors::SharedError> {
        Err(errors::New("unused"))
    }
    fn GetJobLastUpdateTime(
        &self,
        _task_key: &str,
    ) -> Result<Option<SystemTime>, errors::SharedError> {
        Ok(None)
    }
}

struct RuntimeBackend {
    meta: Vec<u8>,
    summary: String,
    fail_summary: bool,
}

impl storage::SQLBackend for RuntimeBackend {
    fn execute(
        &self,
        sql: &str,
        _args: Vec<storage::Value>,
    ) -> Result<storage::SQLResult, storage::Error> {
        let rows = if sql.contains("from mysql.tidb_global_task t where task_key ") {
            vec![storage::chunk::Row::new(vec![
                42_i64.into(),
                crate::taskkey::ForJob(11).into(),
                "ImportInto".into(),
                "pending".into(),
                proto::ImportStepImport.into(),
                0_i64.into(),
                1_i64.into(),
                storage::Value::Time(SystemTime::UNIX_EPOCH),
                "scope".into(),
                1_i64.into(),
                storage::Value::Json("{}".into()),
                "".into(),
                storage::Value::Null,
                storage::Value::Null,
                self.meta.clone().into(),
                "".into(),
                storage::Value::Null,
                storage::Value::Null,
            ])]
        } else if sql.starts_with("select task_key, summary from mysql.tidb_background_subtask") {
            vec![storage::chunk::Row::new(vec![
                "42".into(),
                storage::Value::Json(self.summary.clone()),
            ])]
        } else if sql.starts_with("select summary from mysql.tidb_background_subtask") {
            if self.fail_summary {
                return Err(storage::Error::new("summary failure"));
            }
            vec![storage::chunk::Row::new(vec![storage::Value::Json(
                self.summary.clone(),
            )])]
        } else {
            vec![]
        };
        Ok(storage::SQLResult {
            rows,
            affected_rows: 0,
        })
    }
}

#[test]
fn percent_preserves_go_negative_processed_value() {
    let info = RuntimeInfo {
        Step: proto::ImportStepImport,
        Processed: -5,
        Total: 10,
        ..Default::default()
    };
    assert_eq!(info.Percent(), "-50");
}

#[test]
fn byte_sizes_follow_go_docker_units_format() {
    let info = RuntimeInfo {
        Step: proto::ImportStepImport,
        Total: 1536,
        Processed: -1024,
        Speed: 1024,
        ..Default::default()
    };
    assert_eq!(info.TotalSize(), "1.5KiB");
    assert_eq!(info.ProcessedSize(), "-1024B");
    assert_eq!(info.SpeedStr(), "1KiB/s");
}

#[test]
fn query_progress_is_not_available() {
    let info = RuntimeInfo {
        Step: proto::ImportStepQuery,
        Processed: 10,
        Total: 100,
        Speed: 5,
        ..Default::default()
    };
    assert_eq!(info.Percent(), "N/A");
    assert_eq!(info.TotalSize(), "N/A");
    assert_eq!(info.ProcessedSize(), "N/A");
    assert_eq!(info.SpeedStr(), "N/A");
}

#[test]
fn exported_time_formatter_preserves_go_negative_duration() {
    assert_eq!(FormatSecondAsTime(-1), "00:00:-1");
}

#[test]
fn storage_runtime_provider_decodes_go_progress_history_and_speed() {
    let now = chrono::Utc::now();
    let first = (now - chrono::Duration::seconds(10)).to_rfc3339();
    let last = (now - chrono::Duration::seconds(5)).to_rfc3339();
    let summary = serde_json::json!({
        "row_count": 9, "bytes": 100,
        "progresses": [
            { "bytes": 0, "update_time": first },
            { "bytes": 100, "update_time": last }
        ]
    })
    .to_string();
    let meta = crate::proto::TaskMeta::default().Marshal().unwrap();
    let backend = Arc::new(RuntimeBackend {
        meta,
        summary,
        fail_summary: false,
    });
    let session = storage::sessionctx::Context::with_backend(backend);
    let manager = storage::NewTaskManager(storage::util::SessionPool::new(session));
    let provider = StorageRuntimeInfoProvider::WithManager(manager);
    let info = GetJobRuntimeInfo(&provider, chrono_tz::UTC, 11).unwrap();
    let batch = provider.GetRuntimeInfos(chrono_tz::UTC, &[11, 11]).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[&11].Processed, info.Processed);
    assert_eq!(batch[&11].ImportRows, info.ImportRows);
    assert!(provider.GetRuntimeInfos(chrono_tz::UTC, &[11, 12]).is_err());
    assert_eq!(info.Processed, 100);
    assert_eq!(info.ImportRows, 9);
    assert!(info.Speed > 0);
    assert!(info.UpdateTime.is_some());
}

#[test]
fn subtask_summary_error_precedes_invalid_task_meta_like_go() {
    let backend = Arc::new(RuntimeBackend {
        meta: b"not-json".to_vec(),
        summary: String::new(),
        fail_summary: true,
    });
    let session = storage::sessionctx::Context::with_backend(backend);
    let manager = storage::NewTaskManager(storage::util::SessionPool::new(session));
    let provider = StorageRuntimeInfoProvider::WithManager(manager);
    let error = GetJobRuntimeInfo(&provider, chrono_tz::UTC, 11).unwrap_err();
    assert!(error.to_string().contains("summary failure"));
}

#[test]
fn runtime_update_time_truncates_fraction_and_uses_requested_mysql_location() {
    let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(600);
    assert_eq!(
        convertToMySQLTime(time, chrono_tz::Asia::Shanghai)
            .unwrap()
            .String(),
        "1970-01-01 08:00:00"
    );
}

#[test]
fn job_without_subtask_updates_returns_go_mysql_zero_time() {
    assert_eq!(
        GetJobLastUpdateTime(&NoUpdateProvider, 11).unwrap(),
        astersql_types::time::ZeroTime
    );
}

#[test]
fn speed_window_matches_go_five_three_second_summary_intervals() {
    assert_eq!(speed_window(), std::time::Duration::from_secs(15));
}

#[test]
fn task_error_object_short_circuits_progress_even_with_empty_message() {
    let info = GetJobRuntimeInfo(&EmptyErrorProvider, chrono_tz::UTC, 11).unwrap();
    assert_eq!(info.Processed, 0);
    assert_eq!(info.ImportRows, 0);
}
