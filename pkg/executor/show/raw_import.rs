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

// SHOW RAW uses the importer's full nullable summary and the DXF counters.
// The human SHOW projection has already discarded both.
use super::{ShowResult, chunk, errors};
use crate::{adapter, builder};
use astersql_dxf_framework_proto as proto;
use astersql_dxf_importinto::{
    job::{GetRuntimeInfoForJob, RuntimeInfo, StorageRuntimeInfoProvider},
    scheduler::{ImportJobJsonCodec, withImportJobSession},
};
use astersql_executor_importer as importer;
use astersql_importinto_jobstats::*;
use astersql_planner_core_operator_logicalop::{ShowContents, ShowKind};
use astersql_types::json_binary::{BinaryJSON, ParseBinaryJSONFromString};
use std::time::Duration;

#[derive(Clone)]
pub struct RawImportPlan {
    job_id: Option<i64>,
    user: String,
    has_super: bool,
    chunk_size: usize,
}

impl RawImportPlan {
    pub fn from_show(
        show: &ShowContents,
        user: String,
        has_super: bool,
        chunk_size: usize,
    ) -> Option<Self> {
        (show.Tp == ShowKind::ImportJobs && show.RawImportJob).then_some(Self {
            job_id: show.ImportJobID,
            user,
            has_super,
            chunk_size: chunk_size.max(1),
        })
    }
    pub(crate) fn executor(&self) -> RawImportExec {
        use astersql_parser_types::{NewFieldType, mysql};
        let schema = [mysql::TypeLonglong, mysql::TypeString, mysql::TypeJSON]
            .into_iter()
            .map(|tp| adapter::SchemaColumn {
                field_type: NewFieldType(tp),
            })
            .collect();
        RawImportExec {
            plan: self.clone(),
            schema,
            rows: None,
        }
    }
}
impl builder::PlanData for RawImportPlan {}
impl builder::ShowPlanData for RawImportPlan {
    fn needs_start_ts(&self) -> bool {
        false
    }
    fn raw_import_plan(&self) -> Option<&Self> {
        Some(self)
    }
}

fn raw_summary(s: &importer::Summary) -> RawSummary {
    let mut summary = RawSummary {
        ImportedRows: s.ImportedRows,
        ConflictRows: s.ConflictRowCnt,
        TooManyConflicts: s.TooManyConflicts,
        ..Default::default()
    };
    for (step, part) in [
        (proto::ImportStepEncodeAndSort, &s.EncodeSummary),
        (proto::ImportStepMergeSort, &s.MergeSummary),
        (proto::ImportStepWriteAndIngest, &s.IngestSummary),
        (
            proto::ImportStepCollectConflicts,
            &s.CollectConflictsSummary,
        ),
        (
            proto::ImportStepConflictResolution,
            &s.ResolveConflictsSummary,
        ),
    ] {
        if part.Bytes == 0 && part.RowCnt == 0 {
            continue;
        }
        let mut item = RawStepSummary {
            Name: proto::Step2Str(proto::ImportInto, step),
            ..Default::default()
        };
        if IsConflictStep(&item.Name) {
            item.InputConflicts = part.RowCnt
        } else {
            item.InputBytes = part.Bytes;
            item.InputRows = part.RowCnt
        }
        summary.Steps.push(item);
    }
    summary
}

fn unix(time: astersql_types::time::Time, location: chrono_tz::Tz) -> ShowResult<i64> {
    if time.IsZero() {
        return Ok(0);
    }
    time.GoTime(location)
        .map(|t| t.timestamp())
        .map_err(|e| errors::New(e.to_string()))
}

fn build_stats(
    info: &importer::JobInfo,
    runtime: Option<&RuntimeInfo>,
    location: chrono_tz::Tz,
) -> ShowResult<RawStats> {
    let (status, message) = match runtime {
        Some(r) if r.Status == proto::TaskStateAwaitingResolution => {
            (StatusAwaitingResolution, &r.ErrorMsg)
        }
        _ => (info.Status.as_str(), &info.ErrorMessage),
    };
    let error = (matches!(
        status,
        StatusFailed | StatusCancelled | StatusAwaitingResolution
    ) || !message.is_empty())
    .then(|| RawError {
        Message: message.clone(),
        UserActionRequired: status == StatusAwaitingResolution,
    });
    let update = match runtime {
        Some(r) => r
            .UpdateTime
            .filter(|t| !t.IsZero())
            .unwrap_or(info.UpdateTime),
        None if !info.EndTime.IsZero() => info.EndTime,
        None => info.UpdateTime,
    };
    let mut stats = RawStats {
        Version: ContractVersion,
        JobID: info.ID,
        GroupKey: info.GroupKey.clone(),
        DataSource: info.Parameters.FileLocation.clone(),
        TargetTable: format!(
            "`{}`.`{}`",
            super::escapeIdentifier(&info.TableSchema),
            super::escapeIdentifier(&info.TableName)
        ),
        TableID: info.TableID,
        Phase: info.Step.clone(),
        Status: status.into(),
        StatusCategory: ClassifyStatus(status).into(),
        SourceFileSizeBytes: info.SourceFileSize,
        Error: error,
        Summary: info.Summary.as_deref().map(raw_summary),
        CreatedBy: info.CreatedBy.clone(),
        CreateTimeUnix: unix(info.CreateTime, location)?,
        StartTimeUnix: unix(info.StartTime, location)?,
        EndTimeUnix: unix(info.EndTime, location)?,
        UpdateTimeUnix: unix(update, location)?,
        ..Default::default()
    };
    if let Some(r) = runtime {
        stats.ImportedRows = Some(r.ImportRows);
        let mut step = RawStepStats {
            Name: proto::Step2Str(proto::ImportInto, r.Step),
            ..Default::default()
        };
        if IsConflictStep(&step.Name) {
            step.ProcessedConflicts = r.Processed;
            step.TotalConflicts = r.Total;
            step.SpeedConflictsPerSec = r.Speed;
        } else {
            step.ProcessedBytes = r.Processed;
            step.TotalBytes = r.Total;
            step.SpeedBytesPerSec = r.Speed;
        }
        if r.Speed > 0 && r.Total > 0 {
            step.RemainingSeconds = Some((r.Total.wrapping_sub(r.Processed) / r.Speed).max(0));
        }
        stats.CurrentStep = Some(step);
    } else if info.IsSuccess() {
        stats.ImportedRows = info.Summary.as_ref().map(|s| s.ImportedRows)
    }
    Ok(stats)
}

type RawRow = (i64, String, BinaryJSON);
fn raw_row(info: &importer::JobInfo, runtime: Option<&RuntimeInfo>) -> ShowResult<RawRow> {
    // ImportJobStorageRow::Time decodes the internal session's timestamps in UTC.
    let stats = build_stats(info, runtime, chrono_tz::UTC)?;
    let json = serde_json::to_string(&stats).map_err(|e| errors::New(e.to_string()))?;
    Ok((
        stats.JobID,
        stats.GroupKey,
        ParseBinaryJSONFromString(&json).map_err(|e| errors::New(e.to_string()))?,
    ))
}

fn fetch(plan: &RawImportPlan) -> ShowResult<Vec<RawRow>> {
    let manager =
        astersql_dxf_framework_storage::GetTaskManager().map_err(|e| errors::New(e.to_string()))?;
    plan.fetch_with_manager(&manager)
}

impl RawImportPlan {
    /// Concrete sessions supply their own domain's internal SQL pool.
    pub fn fetch_with_manager(
        &self,
        manager: &astersql_dxf_framework_storage::TaskManager,
    ) -> ShowResult<Vec<RawRow>> {
        let mut jobs = Vec::new();
        withImportJobSession(manager, |executor| {
            jobs = match self.job_id {
                Some(id) => vec![importer::GetJob(
                    executor,
                    &ImportJobJsonCodec,
                    id,
                    &self.user,
                    self.has_super,
                )?],
                None => importer::GetAllViewableJobs(
                    executor,
                    &ImportJobJsonCodec,
                    &self.user,
                    self.has_super,
                )?,
            };
            Ok(())
        })?;
        let ids: Vec<_> = jobs
            .iter()
            .filter(|j| j.Status == StatusRunning)
            .map(|j| j.ID)
            .collect();
        if ids.is_empty() {
            return jobs.iter().map(|job| raw_row(job, None)).collect();
        }
        let provider = StorageRuntimeInfoProvider::New()?;
        if let Some(id) = self.job_id {
            let runtime = GetRuntimeInfoForJob(&provider, chrono_tz::UTC, id)?;
            return Ok(vec![raw_row(&jobs[0], Some(&runtime))?]);
        }
        let runtime = provider.GetRuntimeInfos(chrono_tz::UTC, &ids)?;
        jobs.iter()
            .map(|job| raw_row(job, runtime.get(&job.ID)))
            .collect()
    }
}

pub(crate) struct RawImportExec {
    plan: RawImportPlan,
    schema: Vec<adapter::SchemaColumn>,
    rows: Option<std::vec::IntoIter<RawRow>>,
}
impl adapter::ExecExecutor for RawImportExec {
    fn Open(&mut self) -> ShowResult {
        self.rows = None;
        Ok(())
    }
    fn Close(&mut self) -> ShowResult {
        self.rows = None;
        Ok(())
    }
    fn Next(&mut self, out: &mut chunk::Chunk) -> ShowResult {
        out.GrowAndReset(self.plan.chunk_size);
        if self.rows.is_none() {
            self.rows = Some(fetch(&self.plan)?.into_iter())
        }
        for (id, key, json) in self.rows.as_mut().unwrap().take(out.Capacity().max(1)) {
            out.AppendInt64(0, id);
            if key.is_empty() {
                out.AppendNull(1)
            } else {
                out.AppendString(1, &key)
            }
            out.AppendJSON(2, json);
        }
        Ok(())
    }
    fn Schema(&self) -> &[adapter::SchemaColumn] {
        &self.schema
    }
    fn ChunkConfig(&self) -> adapter::ChunkConfig {
        adapter::ChunkConfig {
            fields: self.schema.iter().map(|c| c.field_type.clone()).collect(),
            initial_capacity: self.plan.chunk_size,
            maximum_chunk_size: self.plan.chunk_size,
        }
    }
    fn NewChunk(&self) -> chunk::Chunk {
        *chunk::NewChunkWithCapacity(self.ChunkConfig().fields, self.plan.chunk_size)
    }
    fn CalculateNoDelay(&self) -> bool {
        false
    }
    fn IsWriteExecutor(&self) -> bool {
        false
    }
    fn CheckForeignKeys(&mut self) -> ShowResult {
        Ok(())
    }
    fn TakeForeignKeyCascades(&mut self) -> Vec<Box<dyn adapter::CascadeBatch>> {
        Vec::new()
    }
    fn HasForeignKeyCascades(&self) -> bool {
        false
    }
    fn PrepareFKCascadeContext(&mut self) {}
    fn AddFKCheckLockDuration(&mut self, _: Duration) {}
    fn Detach(&mut self) -> Option<Box<dyn adapter::ExecExecutor>> {
        None
    }
}

#[cfg(test)]
#[path = "raw_import_test.rs"]
mod tests;
