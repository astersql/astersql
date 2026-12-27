// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use astersql_dxf_framework_proto as dxfproto;
use astersql_dxf_framework_storage as storage;
use astersql_dxf_framework_taskexecutor_execute as execute;
use astersql_dxf_importinto_taskkey::taskkey;
use astersql_errors as errors;
use astersql_parser_mysql as mysql;
use astersql_types as types;

use super::TaskMeta;

#[derive(Clone, Debug)]
/// 单个子任务的运行时摘要（已处理量、行数、速度、更新时间）。
pub struct SubtaskRuntimeSummary {
    /// 当前步骤已处理量（字节或冲突数，视步骤而定）。
    pub Processed: i64,
    /// 已导入/处理行数。
    pub RowCount: i64,
    /// 近期处理速度（每秒）。
    pub Speed: i64,
    /// 摘要最后更新时间。
    pub UpdateTime: SystemTime,
}

#[derive(Clone, Debug)]
/// 从运行时提供者拉取的任务快照（状态、步骤、元数据、子任务列表）。
pub struct TaskRuntimeSnapshot {
    /// 任务状态机当前状态。
    pub State: dxfproto::TaskState,
    /// 当前导入步骤（encode/merge/ingest/冲突处理等）。
    pub Step: dxfproto::Step,
    /// 序列化的 TaskMeta。
    pub Meta: Vec<u8>,
    /// 失败时的错误信息。
    pub ErrorMessage: Option<String>,
    /// 各子任务摘要。
    pub Subtasks: Vec<SubtaskRuntimeSummary>,
}

/// 运行时信息提供者：按 task key 查询任务快照与 job 最后更新时间。
pub trait RuntimeInfoProvider: Send + Sync {
    /// 获取任务运行时快照。
    fn GetTaskRuntime(&self, task_key: &str) -> Result<TaskRuntimeSnapshot, errors::SharedError>;
    /// 获取作业最后更新时间（可能尚无记录）。
    fn GetJobLastUpdateTime(
        &self,
        task_key: &str,
    ) -> Result<Option<SystemTime>, errors::SharedError>;
}

/// 从 DXF 服务任务表与当前 step 的持久化摘要读取运行时快照。
pub struct StorageRuntimeInfoProvider {
    manager: storage::TaskManager,
}

impl StorageRuntimeInfoProvider {
    pub fn New() -> Result<Self, errors::SharedError> {
        Ok(Self {
            manager: storage::GetDXFSvcTaskMgr().map_err(|error| errors::New(error.to_string()))?,
        })
    }

    pub fn WithManager(manager: storage::TaskManager) -> Self {
        Self { manager }
    }
}

#[derive(serde::Deserialize)]
struct WireProgress {
    #[serde(default, rename = "row_count")]
    row_count: i64,
    #[serde(default, rename = "bytes")]
    bytes: i64,
    #[serde(default, rename = "update_time")]
    update_time: Option<String>,
}

#[derive(serde::Deserialize)]
struct WireSubtaskSummary {
    #[serde(default, rename = "row_count")]
    row_count: i64,
    #[serde(default, rename = "bytes")]
    bytes: i64,
    #[serde(default)]
    progresses: Vec<WireProgress>,
}

fn snapshot_from_task(
    task: storage::proto::Task,
    wires: Vec<WireSubtaskSummary>,
) -> Result<TaskRuntimeSnapshot, errors::SharedError> {
    let now = SystemTime::now();
    let mut subtasks = Vec::with_capacity(wires.len());
    for wire in wires {
        let mut summary = execute::SubtaskSummary::default();
        summary.Progresses = wire
            .progresses
            .into_iter()
            .map(|point| {
                let time = point
                    .update_time
                    .as_deref()
                    .map(chrono::DateTime::parse_from_rfc3339)
                    .transpose()
                    .map_err(|error| errors::New(error.to_string()))?
                    .map(|time| time.with_timezone(&chrono::Utc).into())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Ok(execute::Progress {
                    RowCnt: point.row_count,
                    Processed: point.bytes,
                    UpdateTime: time,
                })
            })
            .collect::<Result<Vec<_>, errors::SharedError>>()?;
        subtasks.push(SubtaskRuntimeSummary {
            Processed: wire.bytes,
            RowCount: wire.row_count,
            Speed: summary.GetSpeedInTimeRange(now, execute::SubtaskSpeedUpdateInterval),
            UpdateTime: summary.UpdateTime(),
        });
    }
    Ok(TaskRuntimeSnapshot {
        State: task.State,
        Step: task.Step,
        Meta: task.Meta,
        ErrorMessage: task.Error,
        Subtasks: subtasks,
    })
}

impl StorageRuntimeInfoProvider {
    pub fn GetRuntimeInfos(
        &self,
        location: chrono_tz::Tz,
        job_ids: &[i64],
    ) -> Result<HashMap<i64, RuntimeInfo>, errors::SharedError> {
        let keys: Vec<_> = job_ids.iter().copied().map(taskkey::ForJob).collect();
        let tasks = self
            .manager
            .GetTasksByKeysWithHistory((), &keys)
            .map_err(|e| errors::New(e.to_string()))?;
        let steps = tasks
            .values()
            .filter(|task| task.Error.is_none())
            .map(|task| (task.ID, task.Step))
            .collect();
        let mut summaries = self
            .manager
            .GetSubtaskSummaries::<WireSubtaskSummary>((), &steps)
            .map_err(|e| errors::New(e.to_string()))?;
        let mut result = HashMap::with_capacity(job_ids.len());
        for (&id, key) in job_ids.iter().zip(keys) {
            if result.contains_key(&id) {
                continue;
            }
            let task = tasks
                .get(&key)
                .ok_or_else(|| errors::New(storage::ErrTaskNotFound.to_string()))?;
            let snapshot =
                snapshot_from_task(task.clone(), summaries.remove(&task.ID).unwrap_or_default())?;
            result.insert(id, build_runtime_info(snapshot, location)?);
        }
        Ok(result)
    }
}

impl RuntimeInfoProvider for StorageRuntimeInfoProvider {
    fn GetTaskRuntime(&self, task_key: &str) -> Result<TaskRuntimeSnapshot, errors::SharedError> {
        let task = self
            .manager
            .GetTaskByKeyWithHistory((), task_key.to_owned())
            .map_err(|error| errors::New(error.to_string()))?;
        let rows = self.manager
            .ExecuteSQLWithNewSession(
                (),
                "select summary from mysql.tidb_background_subtask where task_key = %? and step = %?",
                vec![storage::TaskIDToKey(task.ID).into(), task.Step.into()],
            )
            .map_err(|error| errors::New(error.to_string()))?;
        let wires = rows
            .into_iter()
            .map(|row| {
                serde_json::from_slice(&row.GetBytes(0)).map_err(|e| errors::New(e.to_string()))
            })
            .collect::<Result<Vec<WireSubtaskSummary>, _>>()?;
        snapshot_from_task(task, wires)
    }

    fn GetJobLastUpdateTime(
        &self,
        task_key: &str,
    ) -> Result<Option<SystemTime>, errors::SharedError> {
        let task = self
            .manager
            .GetTaskBaseByKeyWithHistory((), task_key.to_owned())
            .map_err(|error| errors::New(error.to_string()))?;
        let mut last_update = None;
        self.manager.WithNewTxn((), |session| {
            let rows = storage::sqlexec::ExecSQL(
                (), session.GetSQLExecutor(),
                "select FROM_UNIXTIME(max(state_update_time)) from\n                    (select state_update_time from mysql.tidb_background_subtask where task_key = %?\n                        union\n                        select state_update_time from mysql.tidb_background_subtask_history where task_key = %?\n                    ) t",
                vec![storage::TaskIDToKey(task.ID).into(), storage::TaskIDToKey(task.ID).into()],
            )?;
            let row = rows.first().ok_or_else(|| storage::Error::new("last update query returned no row"))?;
            if !row.IsNull(0) {
                last_update = Some(row.GetTime(0).0);
            }
            Ok(())
        }).map_err(|error| errors::New(error.to_string()))?;
        Ok(last_update)
    }
}

#[derive(Clone, Debug)]
/// 面向 SHOW IMPORT JOB 等展示的运行时信息聚合结果。
pub struct RuntimeInfo {
    /// 任务状态。
    pub Status: dxfproto::TaskState,
    /// 已导入行数（步骤相关：部分步骤清零或取最终汇总）。
    pub ImportRows: i64,
    /// 错误消息；非空时提前返回，不再聚合进度。
    pub ErrorMsg: String,
    /// 当前步骤。
    pub Step: dxfproto::Step,
    /// 子任务中最新的更新时间。
    pub UpdateTime: Option<types::time::Time>,
    /// 聚合速度。
    pub Speed: i64,
    /// 聚合已处理量。
    pub Processed: i64,
    /// 当前步骤总量（来自 TaskMeta Summary）。
    pub Total: i64,
}

impl Default for RuntimeInfo {
    /// 默认待处理、初始化步骤、空进度。
    fn default() -> Self {
        Self {
            Status: dxfproto::TaskStatePending,
            ImportRows: 0,
            ErrorMsg: String::new(),
            Step: dxfproto::StepInit,
            UpdateTime: None,
            Speed: 0,
            Processed: 0,
            Total: 0,
        }
    }
}

/// 进度/ETA 不可用时的展示占位。
const NOT_AVAILABLE: &str = "N/A";

impl RuntimeInfo {
    /// 是否处于冲突收集或冲突解决步骤（用量词 conflicts 而非字节）。
    fn isConflictStep(&self) -> bool {
        matches!(
            self.Step,
            dxfproto::ImportStepCollectConflicts | dxfproto::ImportStepConflictResolution
        )
    }

    /// 进度百分比字符串；post-process/init 或总量无效时返回 N/A 或 0。
    pub fn Percent(&self) -> String {
        if self.Step == dxfproto::ImportStepQuery {
            return NOT_AVAILABLE.to_owned();
        }
        if matches!(
            self.Step,
            dxfproto::ImportStepPostProcess | dxfproto::StepInit
        ) {
            return NOT_AVAILABLE.to_owned();
        }
        if self.Total <= 0 {
            return "0".to_owned();
        }
        (((self.Processed as f64 / self.Total as f64).min(1.0) * 100.0) as i64).to_string()
    }

    /// 预计剩余时间；速度或总量无效时返回 N/A。
    pub fn ETA(&self) -> String {
        if self.Speed <= 0 || self.Total <= 0 {
            return NOT_AVAILABLE.to_owned();
        }
        FormatSecondAsTime(((self.Total - self.Processed) / self.Speed).max(0))
    }

    /// 当前步骤总量的人类可读形式。
    pub fn TotalSize(&self) -> String {
        if self.Step == dxfproto::ImportStepQuery {
            return NOT_AVAILABLE.to_owned();
        }
        if self.isConflictStep() {
            format!("{} conflicts", self.Total)
        } else {
            format_bytes(self.Total)
        }
    }

    /// 当前步骤已处理量的人类可读形式。
    pub fn ProcessedSize(&self) -> String {
        if self.Step == dxfproto::ImportStepQuery {
            return NOT_AVAILABLE.to_owned();
        }
        if self.isConflictStep() {
            format!("{} conflicts", self.Processed)
        } else {
            format_bytes(self.Processed)
        }
    }

    /// 速度的人类可读形式。
    pub fn SpeedStr(&self) -> String {
        if self.Step == dxfproto::ImportStepQuery {
            return NOT_AVAILABLE.to_owned();
        }
        if self.isConflictStep() {
            format!("{} conflicts/s", self.Speed)
        } else {
            format!("{}/s", format_bytes(self.Speed))
        }
    }
}

/// 将字节数格式化为 B/KiB/MiB/... 字符串。
pub use astersql_importinto_jobstats::FormatSecondAsTime;
use astersql_importinto_jobstats::format_bytes;

/// 按 job ID 聚合运行时信息：合并子任务摘要并按步骤选取 Total/ImportRows。
pub fn GetJobRuntimeInfo(
    provider: &dyn RuntimeInfoProvider,
    location: chrono_tz::Tz,
    job_id: i64,
) -> Result<RuntimeInfo, errors::SharedError> {
    let snapshot = provider.GetTaskRuntime(&taskkey::ForJob(job_id))?;
    build_runtime_info(snapshot, location)
}
fn build_runtime_info(
    snapshot: TaskRuntimeSnapshot,
    location: chrono_tz::Tz,
) -> Result<RuntimeInfo, errors::SharedError> {
    let task_meta = TaskMeta::Unmarshal(&snapshot.Meta)?;
    let has_error = snapshot.ErrorMessage.is_some();
    let mut info = RuntimeInfo {
        Status: snapshot.State,
        Step: snapshot.Step,
        ErrorMsg: snapshot.ErrorMessage.unwrap_or_default(),
        ..Default::default()
    };
    // 已有错误则不再填充进度字段。
    if has_error {
        return Ok(info);
    }
    let mut latest_time = None;
    for summary in snapshot.Subtasks {
        info.Processed = info.Processed.wrapping_add(summary.Processed);
        info.ImportRows = info.ImportRows.wrapping_add(summary.RowCount);
        info.Speed = info.Speed.wrapping_add(summary.Speed);
        if latest_time
            .map(|current| summary.UpdateTime > current)
            .unwrap_or(true)
        {
            latest_time = Some(summary.UpdateTime);
        }
    }
    // post-process 使用任务最终 ImportedRows；非写入类步骤清零 ImportRows。
    if info.Step == dxfproto::ImportStepPostProcess {
        info.ImportRows = task_meta.Summary.ImportedRows;
    } else if !matches!(
        info.Step,
        dxfproto::ImportStepWriteAndIngest | dxfproto::ImportStepImport
    ) {
        info.ImportRows = 0;
    }
    // 按步骤从 TaskMeta Summary 取对应总量（字节或冲突行数）。
    info.Total = match info.Step {
        dxfproto::ImportStepImport | dxfproto::ImportStepWriteAndIngest => {
            task_meta.Summary.IngestSummary.Bytes
        }
        dxfproto::ImportStepEncodeAndSort | dxfproto::ImportStepQuery => {
            task_meta.Summary.EncodeSummary.Bytes
        }
        dxfproto::ImportStepMergeSort => task_meta.Summary.MergeSummary.Bytes,
        dxfproto::ImportStepCollectConflicts => task_meta.Summary.CollectConflictsSummary.RowCnt,
        dxfproto::ImportStepConflictResolution => task_meta.Summary.ResolveConflictsSummary.RowCnt,
        _ => 0,
    };
    if let Some(time) = latest_time.filter(|time| *time != SystemTime::UNIX_EPOCH) {
        info.UpdateTime = Some(convertToMySQLTime(time, location)?);
    }
    Ok(info)
}

/// 按 Go convertToMySQLTime 的顺序先截断秒以下精度，再转为目标时区的 DATETIME。
pub(crate) fn convertToMySQLTime(
    time: SystemTime,
    location: chrono_tz::Tz,
) -> Result<types::time::Time, errors::SharedError> {
    let utc: chrono::DateTime<chrono::Utc> = time.into();
    let truncated = types::time::TruncateFrac(utc.naive_utc(), 0)
        .map_err(|error| errors::New(error.to_string()))?;
    let utc = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(truncated, chrono::Utc);
    let local = utc.with_timezone(&location);
    Ok(types::time::NewTime(
        types::time::FromGoTime(local),
        mysql::r#type::TypeDatetime,
        0,
    ))
}

/// 查询指定 job 的最后更新时间。
pub fn GetJobLastUpdateTime(
    provider: &dyn RuntimeInfoProvider,
    job_id: i64,
) -> Result<types::time::Time, errors::SharedError> {
    match provider.GetJobLastUpdateTime(&taskkey::ForJob(job_id))? {
        Some(time) => convertToMySQLTime(time, chrono_tz::UTC),
        None => Ok(types::time::ZeroTime),
    }
}

/// 共享的运行时信息提供者句柄。
pub type SharedRuntimeInfoProvider = Arc<dyn RuntimeInfoProvider>;

/// 速度滑动窗口时长（秒）。
pub fn speed_window() -> Duration {
    execute::SubtaskSpeedUpdateInterval
}
