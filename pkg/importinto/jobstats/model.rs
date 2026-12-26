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

#![allow(non_snake_case, non_upper_case_globals)]
use serde::{Deserialize, Serialize};
pub const ContractVersion: i64 = 1;
fn zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}
pub const StatusPending: &str = "pending";
pub const StatusRunning: &str = "running";
pub const StatusFinished: &str = "finished";
pub const StatusFailed: &str = "failed";
pub const StatusCancelled: &str = "cancelled";
pub const StatusAwaitingResolution: &str = "awaiting-resolution";
pub const StepInit: &str = "init";
pub const StepPostProcess: &str = "post-process";
pub const StepCollectConflicts: &str = "collect-conflicts";
pub const StepConflictResolution: &str = "conflict-resolution";
pub const StatusCategoryPending: &str = "pending";
pub const StatusCategoryRunning: &str = "running";
pub const StatusCategoryTerminal: &str = "terminal";
pub const StatusCategoryAttentionNeeded: &str = "attention_needed";
pub const StatusCategoryUnknown: &str = "unknown";

pub fn IsConflictStep(step: &str) -> bool {
    matches!(step, StepCollectConflicts | StepConflictResolution)
}
pub fn ClassifyStatus(status: &str) -> &'static str {
    match status {
        StatusPending => StatusCategoryPending,
        StatusRunning => StatusCategoryRunning,
        StatusFinished | StatusCancelled | StatusFailed => StatusCategoryTerminal,
        StatusAwaitingResolution => StatusCategoryAttentionNeeded,
        _ => StatusCategoryUnknown,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawStats {
    #[serde(skip)]
    pub JobID: i64,
    #[serde(skip)]
    pub GroupKey: String,
    #[serde(rename = "version")]
    pub Version: i64,
    #[serde(rename = "data_source", skip_serializing_if = "zero")]
    pub DataSource: String,
    #[serde(rename = "target_table", skip_serializing_if = "zero")]
    pub TargetTable: String,
    #[serde(rename = "table_id", skip_serializing_if = "zero")]
    pub TableID: i64,
    #[serde(rename = "job_phase", skip_serializing_if = "zero")]
    pub Phase: String,
    #[serde(rename = "status", skip_serializing_if = "zero")]
    pub Status: String,
    #[serde(rename = "status_category", skip_serializing_if = "zero")]
    pub StatusCategory: String,
    #[serde(rename = "source_file_size_bytes", skip_serializing_if = "zero")]
    pub SourceFileSizeBytes: i64,
    #[serde(rename = "imported_rows", skip_serializing_if = "zero")]
    pub ImportedRows: Option<i64>,
    #[serde(rename = "error", skip_serializing_if = "zero")]
    pub Error: Option<RawError>,
    #[serde(rename = "summary", skip_serializing_if = "zero")]
    pub Summary: Option<RawSummary>,
    #[serde(rename = "current_step", skip_serializing_if = "zero")]
    pub CurrentStep: Option<RawStepStats>,
    #[serde(rename = "create_time_unix", skip_serializing_if = "zero")]
    pub CreateTimeUnix: i64,
    #[serde(rename = "start_time_unix", skip_serializing_if = "zero")]
    pub StartTimeUnix: i64,
    #[serde(rename = "end_time_unix", skip_serializing_if = "zero")]
    pub EndTimeUnix: i64,
    #[serde(rename = "update_time_unix", skip_serializing_if = "zero")]
    pub UpdateTimeUnix: i64,
    #[serde(rename = "created_by", skip_serializing_if = "zero")]
    pub CreatedBy: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawError {
    #[serde(rename = "message", skip_serializing_if = "zero")]
    pub Message: String,
    #[serde(rename = "user_action_required", skip_serializing_if = "zero")]
    pub UserActionRequired: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawSummary {
    #[serde(rename = "steps", skip_serializing_if = "zero")]
    pub Steps: Vec<RawStepSummary>,
    #[serde(rename = "imported_rows", skip_serializing_if = "zero")]
    pub ImportedRows: i64,
    #[serde(rename = "conflict_rows", skip_serializing_if = "zero")]
    pub ConflictRows: u64,
    #[serde(rename = "too_many_conflicts", skip_serializing_if = "zero")]
    pub TooManyConflicts: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawStepSummary {
    #[serde(rename = "name", skip_serializing_if = "zero")]
    pub Name: String,
    #[serde(rename = "input_bytes", skip_serializing_if = "zero")]
    pub InputBytes: i64,
    #[serde(rename = "input_rows", skip_serializing_if = "zero")]
    pub InputRows: i64,
    #[serde(rename = "input_conflicts", skip_serializing_if = "zero")]
    pub InputConflicts: i64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawStepStats {
    #[serde(rename = "name", skip_serializing_if = "zero")]
    pub Name: String,
    #[serde(rename = "processed_bytes", skip_serializing_if = "zero")]
    pub ProcessedBytes: i64,
    #[serde(rename = "total_bytes", skip_serializing_if = "zero")]
    pub TotalBytes: i64,
    #[serde(rename = "speed_bytes_per_sec", skip_serializing_if = "zero")]
    pub SpeedBytesPerSec: i64,
    #[serde(rename = "processed_conflicts", skip_serializing_if = "zero")]
    pub ProcessedConflicts: i64,
    #[serde(rename = "total_conflicts", skip_serializing_if = "zero")]
    pub TotalConflicts: i64,
    #[serde(rename = "speed_conflicts_per_sec", skip_serializing_if = "zero")]
    pub SpeedConflictsPerSec: i64,
    #[serde(rename = "remaining_seconds", skip_serializing_if = "zero")]
    pub RemainingSeconds: Option<i64>,
}
impl RawStats {
    pub fn IsCompleted(&self) -> bool {
        self.StatusCategory == StatusCategoryTerminal
    }
    pub fn IsFinished(&self) -> bool {
        self.Status == StatusFinished
    }
    pub fn IsFailed(&self) -> bool {
        self.Status == StatusFailed
    }
    pub fn IsCancelled(&self) -> bool {
        self.Status == StatusCancelled
    }
}
#[cfg(test)]
mod model_test;

pub fn format_bytes(value: i64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB", "YiB"];
    let mut size = value as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    // docker/go-units BytesSize uses `%.4g%s`: four significant digits,
    // without a space, and only scales values >= 1024 (including negative values).
    let exponent = if size == 0.0 {
        0
    } else {
        size.abs().log10().floor() as i32
    };
    let digits = (3 - exponent).max(0) as usize;
    let formatted = if exponent >= 4 {
        let scientific = format!("{size:.3e}");
        let (mantissa, power) = scientific.split_once('e').expect("scientific notation");
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        let power: i32 = power.parse().expect("scientific exponent");
        format!("{mantissa}e{power:+03}")
    } else {
        let fixed = format!("{size:.digits$}");
        if fixed.contains('.') {
            fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            fixed
        }
    };
    format!("{formatted}{}", UNITS[unit])
}

/// 将秒数格式化为 `HH:MM:SS`，超过一天则带 `N d` 前缀。
pub fn FormatSecondAsTime(seconds: i64) -> String {
    // Go converts seconds to a signed nanosecond time.Duration, including its
    // overflow and truncation behavior, before formatting each component.
    let duration = seconds.wrapping_mul(1_000_000_000) as f64;
    let total_hours = duration / 3_600_000_000_000.0;
    let hours = total_hours as i64 % 24;
    let minutes = (duration / 60_000_000_000.0) as i64 % 60;
    let seconds = (duration / 1_000_000_000.0) as i64 % 60;
    if total_hours >= 24.0 {
        let days = (total_hours / 24.0) as i64;
        format!("{days} d {hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }
}
