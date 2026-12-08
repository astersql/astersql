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

use crate::{
    server_maintainer::Cancellation,
    service::{MLogPurgeTask, MViewTask, RefreshAlertState},
    time_proxy::Timestamp,
};
use std::{collections::BTreeMap, time::Duration};

pub const ERR_MV_REFRESH_HANDLER_NOT_REGISTERED: &str = "mv refresh handler is not registered";
pub const ERR_MV_LOG_PURGE_HANDLER_NOT_REGISTERED: &str = "mvlog purge handler is not registered";
pub const ERR_MV_TASK_CANCELED_MANUALLY: &str = "materialized view task canceled manually";

/// Session resources required by a concrete MV task handler.
pub trait SessionPool: Send + Sync {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MLogAccumulationTask {
    pub schema_name: String,
    pub log_name: String,
    pub alert_rows: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MLogAnalyzeTask {
    pub schema_name: String,
    pub log_name: String,
    pub reason: String,
    pub ratio: f64,
}

/// All persistence operations needed by the in-memory MV scheduler.
pub trait MVTaskHandler: Send + Sync {
    fn refresh_mv(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mview_id: i64,
    ) -> Result<Option<Timestamp>, String> {
        Err(ERR_MV_REFRESH_HANDLER_NOT_REGISTERED.to_owned())
    }

    fn purge_mv_log(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mlog_id: i64,
    ) -> Result<Option<Timestamp>, String> {
        Err(ERR_MV_LOG_PURGE_HANDLER_NOT_REGISTERED.to_owned())
    }

    fn try_backoff_refresh_manual_cancel(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mview_id: i64,
        _next_refresh: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        Ok((false, None))
    }

    fn try_backoff_purge_manual_cancel(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mlog_id: i64,
        _next_purge: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        Ok((false, None))
    }

    fn load_all_tidb_mv_log_purge(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogPurgeTask>, String> {
        Ok(BTreeMap::new())
    }

    fn sync_mv_refresh_alert_states(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _updated_at: Timestamp,
        _states: &[RefreshAlertState],
    ) -> Result<(), String> {
        Err("MV refresh alert persistence is not registered".to_owned())
    }

    fn cleanup_stale_mv_refresh_alerts(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<(), String> {
        Err("MV refresh alert cleanup is not registered".to_owned())
    }

    fn load_all_tidb_mv_log_accumulation_tasks(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogAccumulationTask>, String> {
        Ok(BTreeMap::new())
    }

    fn load_tidb_mv_log_accumulation_row_counts(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        tasks: &BTreeMap<i64, MLogAccumulationTask>,
    ) -> Result<BTreeMap<i64, u64>, String> {
        if tasks.is_empty() {
            return Ok(BTreeMap::new());
        }
        Err("MV log accumulation counts are not registered".to_owned())
    }

    fn load_all_tidb_mv_log_analyze_tasks(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogAnalyzeTask>, String> {
        Ok(BTreeMap::new())
    }

    fn analyze_mv_log(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mlog_id: i64,
    ) -> Result<(), String> {
        Ok(())
    }

    fn current_tso(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<u64, String> {
        Err("MV history timestamp source is not registered".to_owned())
    }

    fn purge_mv_history_before_tso(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _current_tso: u64,
        _refresh_retention: Duration,
        _purge_retention: Duration,
    ) -> Result<(), String> {
        Err("MV history cleanup is not registered".to_owned())
    }

    fn load_all_tidb_mv_refresh(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MViewTask>, String> {
        Ok(BTreeMap::new())
    }
}

pub fn is_mv_task_canceled_manually(error: &str) -> bool {
    error.contains(ERR_MV_TASK_CANCELED_MANUALLY)
}
