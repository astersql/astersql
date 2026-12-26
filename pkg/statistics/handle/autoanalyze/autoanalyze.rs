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

// 维护 mysql.analyze_jobs，并通过优先级队列调度自动分析。

use std::collections::HashSet;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 查询当前实例上超时且仍 pending/running 的 analyze 作业。
pub const SELECT_ANALYZE_JOBS_ON_CURRENT_INSTANCE_SQL: &str = "SELECT id, process_id FROM mysql.analyze_jobs WHERE instance = %? AND state IN ('pending', 'running') AND update_time < CONVERT_TZ(%?, '+00:00', @@TIME_ZONE)";
/// 查询全局超时且仍 pending/running 的 analyze 作业（含 instance）。
pub const SELECT_ANALYZE_JOBS_SQL: &str = "SELECT id, instance FROM mysql.analyze_jobs WHERE state IN ('pending', 'running') AND update_time < CONVERT_TZ(%?, '+00:00', @@TIME_ZONE)";
/// 批量将指定作业标记为 failed（实例宕机或查询被终止）。
pub const BATCH_UPDATE_ANALYZE_JOB_SQL: &str = "UPDATE mysql.analyze_jobs SET state = 'failed', fail_reason = 'The TiDB Server has either shut down or the analyze query was terminated during the analyze job execution', process_id = NULL WHERE id IN (%?)";
/// job_info / fail_reason 等 TEXT 字段的最大字节长度。
const TEXT_MAX_LENGTH: usize = 65_535;
/// 进度增量超过该行数且距上次 dump 足够久时，才刷到 mysql.analyze_jobs。
const MAX_PROGRESS_DELTA: i64 = 10_000_000;
/// 进度刷盘的最小时间间隔。
const DUMP_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
/// 自动分析模块的简单错误包装。
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// ANALYZE 作业类型：整表分析或全局统计合并。
pub enum JobType {
    /// 表/分区/索引分析。
    TableAnalysis,
    /// 分区表全局统计合并。
    GlobalStatsMerge,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// 作业进度累计器：按增量行数与时间间隔决定是否刷盘。
pub struct AnalyzeProgress {
    /// 尚未刷盘的处理行数增量。
    delta_count: i64,
    /// 上次刷盘时间。
    last_dump: Option<SystemTime>,
}

impl AnalyzeProgress {
    /// 累加处理行数；若超过阈值且间隔足够，返回应刷盘的增量并清零，否则返回 0。
    pub fn update(&mut self, row_count: i64, now: SystemTime) -> i64 {
        self.delta_count += row_count;
        let elapsed = self
            .last_dump
            .and_then(|last| now.duration_since(last).ok())
            .unwrap_or(Duration::MAX);
        if self.delta_count > MAX_PROGRESS_DELTA && elapsed > DUMP_INTERVAL {
            let result = self.delta_count;
            self.delta_count = 0;
            self.last_dump = Some(now);
            result
        } else {
            0
        }
    }

    /// 当前未刷盘的增量行数。
    pub fn delta_count(&self) -> i64 {
        self.delta_count
    }

    /// 设置上次刷盘时间（作业开始时初始化）。
    pub fn set_last_dump_time(&mut self, time: SystemTime) {
        self.last_dump = Some(time);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// 一条 analyze 作业的内存表示，对应 `mysql.analyze_jobs` 一行。
pub struct AnalyzeJob {
    /// 作业主键；插入后由 last_insert_id 填充。
    pub id: Option<u64>,
    /// 库名。
    pub database: String,
    /// 表名。
    pub table: String,
    /// 分区名（非分区表可为空）。
    pub partition: String,
    /// 作业描述（列集合、桶数等）。
    pub job_info: String,
    /// 开始时间。
    pub start_time: Option<SystemTime>,
    /// 结束时间。
    pub end_time: Option<SystemTime>,
    /// 进度累计器。
    pub progress: AnalyzeProgress,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// SQL 绑定参数值。
pub enum SqlValue {
    I64(i64),
    U64(u64),
    Text(String),
    Null,
}

/// 作业存储抽象：执行 SQL、取自增 ID、查询过期作业与存活实例。
pub trait JobStore {
    fn execute(&mut self, sql: &str, args: &[SqlValue]) -> Result<(), Error>;
    fn last_insert_id(&mut self) -> Result<u64, Error>;
    fn stale_jobs_for_instance(&mut self, instance: &str)
    -> Result<Vec<(u64, Option<u64>)>, Error>;
    fn stale_jobs(&mut self) -> Result<Vec<(u64, String)>, Error>;
    fn live_instances(&mut self) -> Result<HashSet<String>, Error>;
}

/// 截断超长文本至 TEXT_MAX_LENGTH，并保证落在 UTF-8 字符边界上。
fn truncate_text(value: &str) -> String {
    if value.len() <= TEXT_MAX_LENGTH {
        return value.to_owned();
    }
    let mut end = TEXT_MAX_LENGTH;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// 插入 pending 状态的 analyze 作业，并回填 `job.id`。
pub fn insert_analyze_job(
    store: &mut impl JobStore,
    job: &mut AnalyzeJob,
    instance: &str,
    process_id: u64,
) -> Result<(), Error> {
    let info = truncate_text(&job.job_info);
    store.execute(
        "INSERT INTO mysql.analyze_jobs (table_schema, table_name, partition_name, job_info, state, instance, process_id) VALUES (%?, %?, %?, %?, %?, %?, %?)",
        &[
            SqlValue::Text(job.database.clone()),
            SqlValue::Text(job.table.clone()),
            SqlValue::Text(job.partition.clone()),
            SqlValue::Text(info),
            SqlValue::Text("pending".into()),
            SqlValue::Text(instance.into()),
            SqlValue::U64(process_id),
        ],
    )?;
    job.id = Some(store.last_insert_id()?);
    Ok(())
}

/// 将作业标记为 running，记录开始时间与进度 dump 起点。
pub fn start_analyze_job(store: &mut impl JobStore, job: Option<&mut AnalyzeJob>, now: SystemTime) {
    let Some(job) = job else { return };
    let Some(id) = job.id else { return };
    job.start_time = Some(now);
    job.progress.set_last_dump_time(now);
    let _ = store.execute(
        "UPDATE mysql.analyze_jobs SET start_time = CONVERT_TZ(%?, '+00:00', @@TIME_ZONE), state = %? WHERE id = %?",
        &[SqlValue::U64(epoch_seconds(now)), SqlValue::Text("running".into()), SqlValue::U64(id)],
    );
}

/// 按进度策略累加 processed_rows；仅在 `update` 返回非 0 时写库。
pub fn update_analyze_job_progress(
    store: &mut impl JobStore,
    job: Option<&mut AnalyzeJob>,
    row_count: i64,
    now: SystemTime,
) {
    let Some(job) = job else { return };
    let Some(id) = job.id else { return };
    let delta = job.progress.update(row_count, now);
    if delta == 0 {
        return;
    }
    let _ = store.execute(
        "UPDATE mysql.analyze_jobs SET processed_rows = processed_rows + %? WHERE id = %?",
        &[SqlValue::I64(delta), SqlValue::U64(id)],
    );
}

/// 结束作业：刷剩余进度（仅 TableAnalysis）、写 end_time/state/fail_reason，清空 process_id。
pub fn finish_analyze_job(
    store: &mut impl JobStore,
    job: Option<&mut AnalyzeJob>,
    failure: Option<&Error>,
    job_type: JobType,
    now: SystemTime,
) {
    let Some(job) = job else { return };
    let Some(id) = job.id else { return };
    job.end_time = Some(now);
    let state = if failure.is_some() {
        "failed"
    } else {
        "finished"
    };
    let mut assignments = Vec::new();
    let mut args = Vec::new();
    // 整表分析结束时把尚未刷盘的进度一并写入。
    if job_type == JobType::TableAnalysis {
        assignments.push("processed_rows = processed_rows + %?");
        args.push(SqlValue::I64(job.progress.delta_count()));
    }
    assignments.push("end_time = CONVERT_TZ(%?, '+00:00', @@TIME_ZONE)");
    args.push(SqlValue::U64(epoch_seconds(now)));
    assignments.push("state = %?");
    args.push(SqlValue::Text(state.into()));
    if let Some(error) = failure {
        assignments.push("fail_reason = %?");
        args.push(SqlValue::Text(truncate_text(&error.0)));
    }
    assignments.push("process_id = NULL");
    args.push(SqlValue::U64(id));
    let sql = format!(
        "UPDATE mysql.analyze_jobs SET {} WHERE id = %?",
        assignments.join(", ")
    );
    let _ = store.execute(&sql, &args);
}

/// 清理当前实例上 process_id 已不在运行集合中的超时作业。
pub fn cleanup_corrupted_jobs_on_current_instance(
    store: &mut impl JobStore,
    instance: &str,
    running_process_ids: &HashSet<u64>,
) -> Result<Vec<u64>, Error> {
    let ids = store
        .stale_jobs_for_instance(instance)?
        .into_iter()
        .filter_map(|(id, process)| {
            process
                .filter(|pid| !running_process_ids.contains(pid))
                .map(|_| id)
        })
        .collect::<Vec<_>>();
    batch_fail_jobs(store, &ids)?;
    Ok(ids)
}

/// 清理归属已下线实例的超时作业。
pub fn cleanup_corrupted_jobs_on_dead_instances(
    store: &mut impl JobStore,
) -> Result<Vec<u64>, Error> {
    let stale = store.stale_jobs()?;
    if stale.is_empty() {
        return Ok(Vec::new());
    }
    let live = store.live_instances()?;
    let ids = stale
        .into_iter()
        .filter_map(|(id, instance)| (!live.contains(&instance)).then_some(id))
        .collect::<Vec<_>>();
    batch_fail_jobs(store, &ids)?;
    Ok(ids)
}

/// 批量将作业标记为 failed。
fn batch_fail_jobs(store: &mut impl JobStore, ids: &[u64]) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    store.execute(
        BATCH_UPDATE_ANALYZE_JOB_SQL,
        &[SqlValue::Text(
            ids.iter().map(u64::to_string).collect::<Vec<_>>().join(","),
        )],
    )
}

/// SystemTime 转 Unix 秒，供 CONVERT_TZ 绑定。
fn epoch_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 判断 `now_minute`（一天中的分钟）是否落在 `[start, end]` 窗口内（支持跨午夜）。
pub fn within_day_time_period(start_minute: u16, end_minute: u16, now_minute: u16) -> bool {
    if start_minute <= end_minute {
        start_minute <= now_minute && now_minute <= end_minute
    } else {
        // 跨午夜：例如 22:00–06:00。
        now_minute >= start_minute || now_minute <= end_minute
    }
}

/// 解析 `HH:MM` 起止时间，并判断当前分钟是否在窗口内。
pub fn parse_auto_analyze_window(
    start: &str,
    end: &str,
    now_minute: u16,
) -> Result<(u16, u16, bool), Error> {
    let start = parse_hhmm(start)?;
    let end = parse_hhmm(end)?;
    Ok((start, end, within_day_time_period(start, end, now_minute)))
}

/// 将 `HH:MM` 解析为一天中的分钟数。
fn parse_hhmm(value: &str) -> Result<u16, Error> {
    let (hour, minute) = value
        .split_once(':')
        .ok_or_else(|| Error(format!("invalid time: {value}")))?;
    let hour: u16 = hour
        .parse()
        .map_err(|_| Error(format!("invalid hour: {value}")))?;
    let minute: u16 = minute
        .parse()
        .map_err(|_| Error(format!("invalid minute: {value}")))?;
    if hour > 23 || minute > 59 {
        return Err(Error(format!("invalid time: {value}")));
    }
    Ok(hour * 60 + minute)
}

/// 优先级队列刷新器接口：分析最高优先级任务及测试钩子。
pub trait PriorityRefresher {
    fn analyze_highest_priority(&mut self) -> bool;
    fn process_dml_changes_for_test(&mut self);
    fn requeue_must_retry_jobs_for_test(&mut self);
    fn wait_finished_for_test(&mut self);
    fn close_priority_queue(&mut self);
    fn close(&mut self);
}

/// 持有 PriorityRefresher 的 StatsAnalyze 门面。
pub struct StatsAnalyze<R> {
    refresher: R,
}

impl<R: PriorityRefresher> StatsAnalyze<R> {
    /// 用给定刷新器构造。
    pub fn new(refresher: R) -> Self {
        Self { refresher }
    }

    /// 驱动优先级队列：测试模式下先处理 DML/重试，再分析最高优先级任务。
    pub fn handle_priority_queue(&mut self, in_test: bool) -> bool {
        if in_test {
            self.refresher.process_dml_changes_for_test();
            self.refresher.requeue_must_retry_jobs_for_test();
        }
        let analyzed = self.refresher.analyze_highest_priority();
        if in_test {
            self.refresher.wait_finished_for_test();
        }
        analyzed
    }

    /// 关闭优先级队列。
    pub fn close_priority_queue(&mut self) {
        self.refresher.close_priority_queue();
    }

    /// 关闭整个分析组件。
    pub fn close(&mut self) {
        self.refresher.close();
    }
}

/// 返回 `now` 往前 10 分钟的时间点（清理超时作业用）。
pub fn ten_minutes_ago(now: SystemTime) -> SystemTime {
    now.checked_sub(Duration::from_secs(600))
        .unwrap_or(UNIX_EPOCH)
}
