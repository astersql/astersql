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
    backpressure::TaskBackpressureController,
    executor::TaskExecutor,
    server_maintainer::{Cancellation, ServerConsistentHash, ServerDiscovery, ServerInfo},
    service_settings::{
        Config, DEFAULT_MV_BASIC_INTERVAL, DEFAULT_MV_HISTORY_GC_RETENTION, TaskBackpressureConfig,
        calc_retry_delay, split_task_concurrency,
    },
    task_handler::{MLogAnalyzeTask, MVTaskHandler, SessionPool, is_mv_task_canceled_manually},
    time_proxy::{Clock, Timestamp, current_clock},
};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    collections::{BTreeMap, BTreeSet},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

const HISTORY_GC_OWNER_KEY: &str = "gc-mv-op-hist";
const REFRESH_ALERT_CLEANUP_OWNER_KEY: &str = "gc-mv-refresh-alert";
const REFRESH_ALERT_SCAN_INTERVAL: Duration = Duration::from_secs(30);
const MLOG_ACCUMULATION_SCAN_INTERVAL: Duration = Duration::from_secs(20 * 60);
const MLOG_ANALYZE_SCAN_INTERVAL: Duration = Duration::from_secs(3 * 60);
const HISTORY_GC_RETRY_MAX_ATTEMPTS: i64 = 8;
const MV_RUN_EVENT_GET_TSO_ERROR: &str = "get_tso_error";
const MV_TASK_DURATION_HISTORY_GC: &str = "history_gc";
const MV_FETCH_TYPE_MLOG_ACCUMULATION: &str = "fetch_mlog_accumulation";

const MANUAL_CANCEL_BACKOFF_DELAY: Duration = Duration::from_secs(2 * 60);
const MAX_NEXT_SCHEDULE_TS: Timestamp = i128::MAX;

const MV_TASK_DURATION_TYPE_REFRESH: &str = "mv_refresh";
const MV_TASK_DURATION_TYPE_PURGE: &str = "mvlog_purge";
const MV_TASK_DURATION_TYPE_MLOG_ANALYZE: &str = "mvlog_analyze";
const MV_FETCH_TYPE_MLOG_PURGE: &str = "fetch_mlog";
const MV_FETCH_TYPE_MVIEW_REFRESH: &str = "fetch_mviews";
const MV_FETCH_TYPE_MLOG_ANALYZE: &str = "fetch_mlog_analyze";
const MV_DURATION_RESULT_SUCCESS: &str = "success";
const MV_DURATION_RESULT_FAILED: &str = "failed";

pub(crate) const MV_RUN_EVENT_INIT_FAILED: &str = "init_failed";
pub(crate) const MV_RUN_EVENT_SERVER_CHANGED: &str = "server_changed";
pub(crate) const MV_RUN_EVENT_SERVER_REFRESH_ERROR: &str = "server_refresh_error";
pub(crate) const MV_RUN_EVENT_FETCH_BY_DDL: &str = "fetch_meta_by_ddl";
pub(crate) const MV_RUN_EVENT_FETCH_BY_INTERVAL: &str = "fetch_meta_by_interval";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskExecutorMetricsSnapshot {
    pub submitted_count: i64,
    pub finished_count: i64,
    pub failed_count: i64,
    pub timeout_count: i64,
    pub rejected_count: i64,
    pub backpressure_count: i64,
    pub running_count: i64,
    pub waiting_count: i64,
    pub timed_out_running_count: i64,
    pub backpressure_blocked: i64,
}

impl TaskExecutorMetricsSnapshot {
    fn add(self, other: Self) -> Self {
        Self {
            submitted_count: self.submitted_count + other.submitted_count,
            finished_count: self.finished_count + other.finished_count,
            failed_count: self.failed_count + other.failed_count,
            timeout_count: self.timeout_count + other.timeout_count,
            rejected_count: self.rejected_count + other.rejected_count,
            backpressure_count: self.backpressure_count + other.backpressure_count,
            running_count: self.running_count + other.running_count,
            waiting_count: self.waiting_count + other.waiting_count,
            timed_out_running_count: self.timed_out_running_count + other.timed_out_running_count,
            backpressure_blocked: self.backpressure_blocked + other.backpressure_blocked,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MVServiceMetricsSnapshot {
    pub mv_count: i64,
    pub mvlog_count: i64,
    pub refresh_warning_count: i64,
    pub refresh_overdue_count: i64,
    pub log_accumulation_count: i64,
    pub running_mv_refresh_count: i64,
    pub running_mvlog_purge_count: i64,
    pub running_mvlog_analyze_count: i64,
    pub mlog_analyze_task_count: i64,
    pub executor: TaskExecutorMetricsSnapshot,
    pub refresh_executor: TaskExecutorMetricsSnapshot,
    pub purge_executor: TaskExecutorMetricsSnapshot,
    pub mlog_analyze_executor: TaskExecutorMetricsSnapshot,
}

pub trait MVMetricsReporter: Send + Sync {
    fn report_metrics(&self, _snapshot: MVServiceMetricsSnapshot) {}
    fn observe_task_duration(&self, _task_type: &str, _result: &str, _duration: Duration) {}
    fn observe_run_event(&self, _event_type: &str) {}
}

pub trait Helper: ServerDiscovery + MVTaskHandler + MVMetricsReporter {}
impl<T> Helper for T where T: ServerDiscovery + MVTaskHandler + MVMetricsReporter {}

#[derive(Debug)]
struct TaskSchedule {
    next: Timestamp,
    order: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshAlertIdentity {
    pub schema_name: String,
    pub view_name: String,
    pub warning_seconds: i64,
    pub overdue_seconds: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshAlertLevel {
    Warning,
    Overdue,
}

impl RefreshAlertLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Overdue => "overdue",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshAlertState {
    pub view_id: i64,
    pub identity: RefreshAlertIdentity,
    pub last_success_time: Option<Timestamp>,
    pub level: Option<RefreshAlertLevel>,
}

#[derive(Default)]
struct RefreshAlertMetadata {
    identity: Option<RefreshAlertIdentity>,
    last_success_read_tso: u64,
    last_success_time: Option<Timestamp>,
    persisted_alert_level: Option<String>,
    persisted_alert_snapshot_matches: bool,
}

#[derive(Default)]
struct RefreshAlertTask {
    next_refresh: Timestamp,
    metadata: RefreshAlertMetadata,
    last_synced_read_tso: Option<u64>,
    last_logged_warning_tso: u64,
    last_logged_overdue_tso: u64,
}

pub struct MViewTask {
    pub id: i64,
    refresh_alert: Mutex<RefreshAlertMetadata>,
    schedule: Mutex<TaskSchedule>,
    retry_count: AtomicI64,
}

impl MViewTask {
    pub fn new(id: i64, next_refresh: Timestamp) -> Self {
        Self {
            id,
            refresh_alert: Mutex::default(),
            schedule: Mutex::new(TaskSchedule {
                next: next_refresh,
                order: next_refresh,
            }),
            retry_count: AtomicI64::new(0),
        }
    }

    pub fn with_refresh_alert_metadata(
        mut self,
        identity: Option<RefreshAlertIdentity>,
        last_success_read_tso: u64,
        last_success_time: Option<Timestamp>,
    ) -> Self {
        *self.refresh_alert.get_mut().unwrap() = RefreshAlertMetadata {
            identity,
            last_success_read_tso,
            last_success_time,
            persisted_alert_level: None,
            persisted_alert_snapshot_matches: false,
        };
        self
    }

    pub fn with_persisted_refresh_alert_state(
        mut self,
        level: Option<String>,
        snapshot_matches: bool,
    ) -> Self {
        let metadata = self.refresh_alert.get_mut().unwrap();
        metadata.persisted_alert_level = level;
        metadata.persisted_alert_snapshot_matches = snapshot_matches;
        self
    }

    pub fn persisted_refresh_alert_state(&self) -> (Option<String>, bool) {
        let metadata = self.refresh_alert.lock().unwrap();
        (
            metadata.persisted_alert_level.clone(),
            metadata.persisted_alert_snapshot_matches,
        )
    }

    pub fn next_refresh(&self) -> Timestamp {
        self.schedule.lock().unwrap().next
    }

    pub fn retry_count(&self) -> i64 {
        self.retry_count.load(Ordering::SeqCst)
    }
}

pub struct MLogPurgeTask {
    pub id: i64,
    schedule: Mutex<TaskSchedule>,
    retry_count: AtomicI64,
}

impl MLogPurgeTask {
    pub fn new(id: i64, next_purge: Timestamp) -> Self {
        Self {
            id,
            schedule: Mutex::new(TaskSchedule {
                next: next_purge,
                order: next_purge,
            }),
            retry_count: AtomicI64::new(0),
        }
    }

    pub fn next_purge(&self) -> Timestamp {
        self.schedule.lock().unwrap().next
    }

    pub fn retry_count(&self) -> i64 {
        self.retry_count.load(Ordering::SeqCst)
    }
}

trait ScheduledTask: Send + Sync + 'static {
    fn id(&self) -> i64;
    fn schedule(&self) -> &Mutex<TaskSchedule>;
}

impl ScheduledTask for MViewTask {
    fn id(&self) -> i64 {
        self.id
    }
    fn schedule(&self) -> &Mutex<TaskSchedule> {
        &self.schedule
    }
}

impl ScheduledTask for MLogPurgeTask {
    fn id(&self) -> i64 {
        self.id
    }
    fn schedule(&self) -> &Mutex<TaskSchedule> {
        &self.schedule
    }
}

struct ScheduledQueue<T: ScheduledTask> {
    pending: BTreeMap<i64, Arc<T>>,
    ordered: BTreeSet<(Timestamp, i64)>,
}

impl<T: ScheduledTask> Default for ScheduledQueue<T> {
    fn default() -> Self {
        Self {
            pending: BTreeMap::new(),
            ordered: BTreeSet::new(),
        }
    }
}

impl<T: ScheduledTask> ScheduledQueue<T> {
    fn rebuild(&mut self, new_pending: BTreeMap<i64, T>) {
        let new_ids: BTreeSet<i64> = new_pending.keys().copied().collect();
        for (id, new_task) in new_pending {
            if let Some(old_task) = self.pending.get(&id) {
                let new_next = new_task.schedule().lock().unwrap().next;
                let mut schedule = old_task.schedule().lock().unwrap();
                if schedule.next != new_next {
                    schedule.next = new_next;
                    if schedule.order != MAX_NEXT_SCHEDULE_TS {
                        self.ordered.remove(&(schedule.order, id));
                        schedule.order = new_next;
                        self.ordered.insert((schedule.order, id));
                    }
                }
            } else {
                let task = Arc::new(new_task);
                let order = task.schedule().lock().unwrap().order;
                self.ordered.insert((order, id));
                self.pending.insert(id, task);
            }
        }

        let removed: Vec<i64> = self
            .pending
            .keys()
            .filter(|id| !new_ids.contains(id))
            .copied()
            .collect();
        for id in removed {
            if let Some(task) = self.pending.remove(&id) {
                let order = task.schedule().lock().unwrap().order;
                self.ordered.remove(&(order, id));
            }
        }
    }

    fn due(&mut self, now: Timestamp) -> Vec<Arc<T>> {
        let mut result = Vec::new();
        loop {
            let Some((order, id)) = self.ordered.iter().next().copied() else {
                break;
            };
            if order == MAX_NEXT_SCHEDULE_TS || order > now {
                break;
            }
            self.ordered.remove(&(order, id));
            let Some(task) = self.pending.get(&id).cloned() else {
                continue;
            };
            task.schedule().lock().unwrap().order = MAX_NEXT_SCHEDULE_TS;
            self.ordered.insert((MAX_NEXT_SCHEDULE_TS, id));
            result.push(task);
        }
        result
    }

    fn contains_exact(&self, task: &Arc<T>) -> bool {
        self.pending
            .get(&task.id())
            .is_some_and(|current| Arc::ptr_eq(current, task))
    }

    fn remove_exact(&mut self, task: &Arc<T>) {
        let Some(current) = self.pending.get(&task.id()).cloned() else {
            return;
        };
        if !Arc::ptr_eq(&current, task) {
            return;
        }
        let order = current.schedule().lock().unwrap().order;
        self.ordered.remove(&(order, task.id()));
        self.pending.remove(&task.id());
    }

    fn reschedule_exact(&mut self, task: &Arc<T>, next: Timestamp, update_metadata: bool) {
        let Some(current) = self.pending.get(&task.id()).cloned() else {
            return;
        };
        if !Arc::ptr_eq(&current, task) {
            return;
        }
        let mut schedule = current.schedule().lock().unwrap();
        self.ordered.remove(&(schedule.order, task.id()));
        if update_metadata {
            schedule.next = next;
        }
        schedule.order = next;
        self.ordered.insert((next, task.id()));
    }

    fn next_due(&self) -> Option<Timestamp> {
        self.ordered.iter().next().map(|(time, _)| *time)
    }

    fn len(&self) -> usize {
        self.pending.len()
    }
}

#[derive(Default)]
struct RuntimeMetrics {
    mv_count: AtomicI64,
    mvlog_count: AtomicI64,
    running_mv_refresh_count: AtomicI64,
    running_mvlog_purge_count: AtomicI64,
    running_mvlog_analyze_count: AtomicI64,
    mlog_analyze_task_count: AtomicI64,
    refresh_warning_count: AtomicI64,
    refresh_overdue_count: AtomicI64,
    log_accumulation_count: AtomicI64,
}

struct HelperDiscovery {
    helper: Arc<dyn Helper>,
}

impl ServerDiscovery for HelperDiscovery {
    fn server_filter(&self, info: &ServerInfo) -> bool {
        self.helper.server_filter(info)
    }

    fn get_server_info(&self) -> Result<ServerInfo, String> {
        self.helper.get_server_info()
    }

    fn get_all_server_info(
        &self,
        ctx: &Cancellation,
    ) -> Result<BTreeMap<String, ServerInfo>, String> {
        self.helper.get_all_server_info(ctx)
    }
}

pub struct MVService {
    pub(crate) session_pool: Arc<dyn SessionPool>,
    pub(crate) ctx: Cancellation,
    pub(crate) sch: ServerConsistentHash,
    pub(crate) refresh_executor: Arc<TaskExecutor>,
    pub(crate) purge_executor: Arc<TaskExecutor>,
    pub(crate) mlog_analyze_executor: Arc<TaskExecutor>,
    pub(crate) refresh_task_concurrency_ratio_bits: AtomicU64,
    pub(crate) refresh_concurrency: AtomicUsize,
    pub(crate) purge_concurrency: AtomicUsize,
    ddl_dirty: AtomicBool,
    wake_tx: Sender<()>,
    wake_rx: Receiver<()>,
    pub(crate) helper: Arc<dyn Helper>,
    pub(crate) fetch_interval_millis: AtomicI64,
    pub(crate) basic_interval: Duration,
    pub(crate) server_refresh_interval: Duration,
    pub(crate) retry_base_delay_millis: AtomicI64,
    pub(crate) retry_max_delay_millis: AtomicI64,
    pub(crate) backpressure_config: RwLock<TaskBackpressureConfig>,
    last_meta_fetch_millis: AtomicI64,
    metrics: RuntimeMetrics,
    mview_refresh: Mutex<ScheduledQueue<MViewTask>>,
    mlog_purge: Mutex<ScheduledQueue<MLogPurgeTask>>,
    mlog_analyze_tasks: Mutex<BTreeSet<i64>>,
    clock: Clock,
    next_refresh_alert_scan_millis: AtomicI64,
    refresh_alerts: Mutex<BTreeMap<i64, RefreshAlertTask>>,
    next_log_accumulation_scan_millis: AtomicI64,
    log_accumulation_scan_running: AtomicBool,
    next_mlog_analyze_scan_millis: AtomicI64,
    mlog_analyze_scan_running: AtomicBool,
    pub(crate) refresh_hist_retention_millis: AtomicU64,
    pub(crate) purge_hist_retention_millis: AtomicU64,
    next_history_gc_millis: AtomicI64,
    history_gc_retry_count: AtomicI64,
    history_gc_running: AtomicBool,
}

impl MVService {
    pub(crate) fn new_with_config(
        ctx: Cancellation,
        session_pool: Arc<dyn SessionPool>,
        helper: Arc<dyn Helper>,
        config: Config,
    ) -> Arc<Self> {
        let (refresh_concurrency, purge_concurrency) = split_task_concurrency(
            config.task_max_concurrency,
            config.refresh_task_concurrency_ratio,
        );
        let clock = current_clock();
        let discovery = Arc::new(HelperDiscovery {
            helper: helper.clone(),
        });
        let sch = ServerConsistentHash::with_clock(
            ctx.clone(),
            config.server_consistent_hash_replicas,
            discovery,
            clock.clone(),
        );
        let (wake_tx, wake_rx) = bounded(1);
        let service = Arc::new(Self {
            session_pool,
            ctx,
            sch,
            refresh_executor: TaskExecutor::with_clock(
                refresh_concurrency as isize,
                config.refresh_task_timeout,
                clock.clone(),
            ),
            purge_executor: TaskExecutor::with_clock(
                purge_concurrency as isize,
                config.purge_task_timeout,
                clock.clone(),
            ),
            mlog_analyze_executor: TaskExecutor::with_clock(
                config.mlog_analyze_task_concurrency as isize,
                Duration::ZERO,
                clock.clone(),
            ),
            refresh_task_concurrency_ratio_bits: AtomicU64::new(
                config.refresh_task_concurrency_ratio.to_bits(),
            ),
            refresh_concurrency: AtomicUsize::new(refresh_concurrency),
            purge_concurrency: AtomicUsize::new(purge_concurrency),
            ddl_dirty: AtomicBool::new(false),
            wake_tx,
            wake_rx,
            helper,
            fetch_interval_millis: AtomicI64::new(0),
            basic_interval: config.basic_interval,
            server_refresh_interval: config.server_refresh_interval,
            retry_base_delay_millis: AtomicI64::new(0),
            retry_max_delay_millis: AtomicI64::new(0),
            backpressure_config: RwLock::new(TaskBackpressureConfig::default()),
            last_meta_fetch_millis: AtomicI64::new(0),
            metrics: RuntimeMetrics::default(),
            mview_refresh: Mutex::new(ScheduledQueue::default()),
            mlog_purge: Mutex::new(ScheduledQueue::default()),
            mlog_analyze_tasks: Mutex::new(BTreeSet::new()),
            clock,
            next_refresh_alert_scan_millis: AtomicI64::new(0),
            refresh_alerts: Mutex::default(),
            next_log_accumulation_scan_millis: AtomicI64::new(0),
            log_accumulation_scan_running: AtomicBool::new(false),
            next_mlog_analyze_scan_millis: AtomicI64::new(0),
            mlog_analyze_scan_running: AtomicBool::new(false),
            refresh_hist_retention_millis: AtomicU64::new(
                DEFAULT_MV_HISTORY_GC_RETENTION.as_millis() as u64,
            ),
            purge_hist_retention_millis: AtomicU64::new(
                DEFAULT_MV_HISTORY_GC_RETENTION.as_millis() as u64,
            ),
            next_history_gc_millis: AtomicI64::new(0),
            history_gc_retry_count: AtomicI64::new(0),
            history_gc_running: AtomicBool::new(false),
        });
        service
            .set_mview_refresh_hist_retention(config.mview_refresh_hist_retention)
            .expect("invalid MV service refresh history retention");
        service
            .set_mlog_purge_hist_retention(config.mlog_purge_hist_retention)
            .expect("invalid MV service purge history retention");
        service.schedule_history_gc(service.clock.now(), service.history_gc_interval());
        service
            .set_fetch_interval(config.fetch_interval)
            .unwrap_or_else(|error| panic!("invalid MV service fetch interval config: {error}"));
        service
            .set_retry_delay_config(config.retry_base_delay, config.retry_max_delay)
            .unwrap_or_else(|error| panic!("invalid MV service retry config: {error}"));
        service
            .set_task_backpressure_config(config.task_backpressure)
            .unwrap_or_else(|error| panic!("invalid MV service backpressure config: {error}"));
        service
    }

    fn wake(&self) {
        let _ = self.wake_tx.try_send(());
    }

    fn snapshot_executor(executor: &TaskExecutor) -> TaskExecutorMetricsSnapshot {
        TaskExecutorMetricsSnapshot {
            submitted_count: executor.metrics.submitted.load(Ordering::SeqCst),
            finished_count: executor.metrics.finished.load(Ordering::SeqCst),
            failed_count: executor.metrics.failed.load(Ordering::SeqCst),
            timeout_count: executor.metrics.timeout.load(Ordering::SeqCst),
            rejected_count: executor.metrics.rejected.load(Ordering::SeqCst),
            backpressure_count: executor.metrics.backpressure.load(Ordering::SeqCst),
            running_count: executor.metrics.running.load(Ordering::SeqCst),
            waiting_count: executor.metrics.waiting.load(Ordering::SeqCst),
            timed_out_running_count: executor.metrics.timed_out_running.load(Ordering::SeqCst),
            backpressure_blocked: executor.metrics.backpressure_blocked.load(Ordering::SeqCst),
        }
    }

    pub fn combined_task_executor_metrics(&self) -> TaskExecutorMetricsSnapshot {
        Self::snapshot_executor(&self.refresh_executor)
            .add(Self::snapshot_executor(&self.purge_executor))
            .add(Self::snapshot_executor(&self.mlog_analyze_executor))
    }

    pub fn metrics_snapshot(&self) -> MVServiceMetricsSnapshot {
        let refresh_executor = Self::snapshot_executor(&self.refresh_executor);
        let purge_executor = Self::snapshot_executor(&self.purge_executor);
        let mlog_analyze_executor = Self::snapshot_executor(&self.mlog_analyze_executor);
        let report_refresh_alerts = self.refresh_alert_owners().1;
        MVServiceMetricsSnapshot {
            refresh_warning_count: if report_refresh_alerts {
                self.metrics.refresh_warning_count.load(Ordering::SeqCst)
            } else {
                0
            },
            refresh_overdue_count: if report_refresh_alerts {
                self.metrics.refresh_overdue_count.load(Ordering::SeqCst)
            } else {
                0
            },
            log_accumulation_count: self.metrics.log_accumulation_count.load(Ordering::SeqCst),
            mv_count: self.metrics.mv_count.load(Ordering::SeqCst),
            mvlog_count: self.metrics.mvlog_count.load(Ordering::SeqCst),
            running_mv_refresh_count: self.metrics.running_mv_refresh_count.load(Ordering::SeqCst),
            running_mvlog_purge_count: self
                .metrics
                .running_mvlog_purge_count
                .load(Ordering::SeqCst),
            running_mvlog_analyze_count: self
                .metrics
                .running_mvlog_analyze_count
                .load(Ordering::SeqCst),
            mlog_analyze_task_count: self.metrics.mlog_analyze_task_count.load(Ordering::SeqCst),
            executor: refresh_executor
                .add(purge_executor)
                .add(mlog_analyze_executor),
            refresh_executor,
            purge_executor,
            mlog_analyze_executor,
        }
    }

    pub fn pending_task_counts(&self) -> (usize, usize) {
        (
            self.mlog_purge.lock().unwrap().len(),
            self.mview_refresh.lock().unwrap().len(),
        )
    }

    fn run_task_executors(self: &Arc<Self>) {
        self.refresh_executor.run();
        self.purge_executor.run();
        self.mlog_analyze_executor.run();
    }

    fn close_task_executors(&self) {
        self.refresh_executor.close();
        self.purge_executor.close();
        self.mlog_analyze_executor.close();
    }

    fn fetch_exec_tasks(&self, now: Timestamp) -> (Vec<Arc<MLogPurgeTask>>, Vec<Arc<MViewTask>>) {
        let purge = self.mlog_purge.lock().unwrap().due(now);
        let refresh = self.mview_refresh.lock().unwrap().due(now);
        (purge, refresh)
    }

    fn refresh_mviews(self: &Arc<Self>, tasks: Vec<Arc<MViewTask>>) {
        for task in tasks {
            let service = self.clone();
            let id = task.id;
            self.refresh_executor.submit(
                format!("mv-refresh/{id}"),
                Box::new(move || service.execute_refresh_task(task)),
            );
        }
    }

    fn purge_mlogs(self: &Arc<Self>, tasks: Vec<Arc<MLogPurgeTask>>) {
        for task in tasks {
            let service = self.clone();
            let id = task.id;
            self.purge_executor.submit(
                format!("mvlog-purge/{id}"),
                Box::new(move || service.execute_purge_task(task)),
            );
        }
    }

    fn execute_refresh_task(self: &Arc<Self>, task: Arc<MViewTask>) -> Result<(), String> {
        if !self.mview_refresh.lock().unwrap().contains_exact(&task) {
            return Ok(());
        }
        self.metrics
            .running_mv_refresh_count
            .fetch_add(1, Ordering::SeqCst);
        let started = self.clock.now();
        let execution = catch_unwind(AssertUnwindSafe(|| {
            self.helper
                .refresh_mv(&self.ctx, self.session_pool.as_ref(), task.id)
        }));
        self.metrics
            .running_mv_refresh_count
            .fetch_sub(1, Ordering::SeqCst);
        let result = match execution {
            Ok(result) => result,
            Err(panic) => Err(format!(
                "refresh MV task panicked: {}",
                panic_message(panic)
            )),
        };
        self.observe_task_duration(MV_TASK_DURATION_TYPE_REFRESH, started, &result);
        self.handle_refresh_task_result(&task, &result);
        result.map(|_| ())
    }

    fn execute_purge_task(self: &Arc<Self>, task: Arc<MLogPurgeTask>) -> Result<(), String> {
        if !self.mlog_purge.lock().unwrap().contains_exact(&task) {
            return Ok(());
        }
        self.metrics
            .running_mvlog_purge_count
            .fetch_add(1, Ordering::SeqCst);
        let started = self.clock.now();
        let execution = catch_unwind(AssertUnwindSafe(|| {
            self.helper
                .purge_mv_log(&self.ctx, self.session_pool.as_ref(), task.id)
        }));
        self.metrics
            .running_mvlog_purge_count
            .fetch_sub(1, Ordering::SeqCst);
        let result = match execution {
            Ok(result) => result,
            Err(panic) => Err(format!(
                "purge MV log task panicked: {}",
                panic_message(panic)
            )),
        };
        self.observe_task_duration(MV_TASK_DURATION_TYPE_PURGE, started, &result);
        self.handle_purge_task_result(&task, &result);
        result.map(|_| ())
    }

    fn analyze_mlogs(self: &Arc<Self>, tasks: BTreeMap<i64, MLogAnalyzeTask>) {
        for (id, task) in tasks {
            log::info!(
                "mv service: mlog analyze needed; mvlog_id={id}; schema={}; mlog={}; reason={}; ratio={}",
                task.schema_name,
                task.log_name,
                task.reason,
                task.ratio,
            );
            if !self.mark_mlog_analyze_task_submitted(id) {
                continue;
            }
            let service = Arc::clone(self);
            if !self.mlog_analyze_executor.submit(
                format!("mvlog-analyze/{id}"),
                Box::new(move || service.execute_mlog_analyze_task(id)),
            ) {
                self.unmark_mlog_analyze_task_submitted(id);
            }
        }
    }

    fn execute_mlog_analyze_task(self: &Arc<Self>, id: i64) -> Result<(), String> {
        self.metrics
            .running_mvlog_analyze_count
            .fetch_add(1, Ordering::SeqCst);
        let started = self.clock.now();
        let execution = catch_unwind(AssertUnwindSafe(|| {
            self.helper
                .analyze_mv_log(&self.ctx, self.session_pool.as_ref(), id)
        }));
        self.metrics
            .running_mvlog_analyze_count
            .fetch_sub(1, Ordering::SeqCst);
        self.unmark_mlog_analyze_task_submitted(id);
        let result = match execution {
            Ok(result) => result,
            Err(panic) => Err(format!(
                "analyze MV log task panicked: {}",
                panic_message(panic)
            )),
        };
        self.helper.observe_task_duration(
            MV_TASK_DURATION_TYPE_MLOG_ANALYZE,
            if result.is_ok() {
                MV_DURATION_RESULT_SUCCESS
            } else {
                MV_DURATION_RESULT_FAILED
            },
            nanos_to_duration(self.clock.since(started)),
        );
        if let Err(error) = &result {
            log::warn!("analyze MV log task failed; mvlog_id={id}; error={error}");
        }
        result
    }

    fn mark_mlog_analyze_task_submitted(&self, id: i64) -> bool {
        let mut running = self.mlog_analyze_tasks.lock().unwrap();
        if !running.insert(id) {
            return false;
        }
        self.metrics
            .mlog_analyze_task_count
            .store(running.len() as i64, Ordering::SeqCst);
        true
    }

    fn unmark_mlog_analyze_task_submitted(&self, id: i64) {
        let mut running = self.mlog_analyze_tasks.lock().unwrap();
        running.remove(&id);
        self.metrics
            .mlog_analyze_task_count
            .store(running.len() as i64, Ordering::SeqCst);
    }

    fn observe_task_duration(
        &self,
        task_type: &str,
        started: Timestamp,
        result: &Result<Option<Timestamp>, String>,
    ) {
        self.helper.observe_task_duration(
            task_type,
            if result.is_ok() {
                MV_DURATION_RESULT_SUCCESS
            } else {
                MV_DURATION_RESULT_FAILED
            },
            nanos_to_duration(self.clock.since(started)),
        );
    }

    fn handle_refresh_task_result(
        &self,
        task: &Arc<MViewTask>,
        result: &Result<Option<Timestamp>, String>,
    ) {
        match result {
            Err(error) if is_mv_task_canceled_manually(error) => {
                task.retry_count.store(0, Ordering::SeqCst);
                let local_next = add_duration(self.clock.now(), MANUAL_CANCEL_BACKOFF_DELAY);
                match self.helper.try_backoff_refresh_manual_cancel(
                    &self.ctx,
                    self.session_pool.as_ref(),
                    task.id,
                    local_next,
                ) {
                    Ok((true, Some(applied_next))) => self
                        .mview_refresh
                        .lock()
                        .unwrap()
                        .reschedule_exact(task, applied_next, true),
                    Ok((true, None)) => self.remove_mview_task(task),
                    Ok((false, _)) | Err(_) => self
                        .mview_refresh
                        .lock()
                        .unwrap()
                        .reschedule_exact(task, local_next, false),
                }
            }
            Err(error) => {
                let retry_count = task.retry_count.fetch_add(1, Ordering::SeqCst) + 1;
                let next = add_duration(self.clock.now(), self.retry_delay(retry_count));
                self.mview_refresh
                    .lock()
                    .unwrap()
                    .reschedule_exact(task, next, false);
                log::warn!(
                    "refresh MV task failed, rescheduled for retry; mview_id={}; error={error}",
                    task.id
                );
            }
            Ok(None) => {
                task.retry_count.store(0, Ordering::SeqCst);
                self.remove_mview_task(task);
            }
            Ok(Some(next)) => {
                task.retry_count.store(0, Ordering::SeqCst);
                self.mview_refresh
                    .lock()
                    .unwrap()
                    .reschedule_exact(task, *next, true);
            }
        }
        self.wake();
    }

    fn handle_purge_task_result(
        &self,
        task: &Arc<MLogPurgeTask>,
        result: &Result<Option<Timestamp>, String>,
    ) {
        match result {
            Err(error) if is_mv_task_canceled_manually(error) => {
                task.retry_count.store(0, Ordering::SeqCst);
                let local_next = add_duration(self.clock.now(), MANUAL_CANCEL_BACKOFF_DELAY);
                match self.helper.try_backoff_purge_manual_cancel(
                    &self.ctx,
                    self.session_pool.as_ref(),
                    task.id,
                    local_next,
                ) {
                    Ok((true, Some(applied_next))) => self
                        .mlog_purge
                        .lock()
                        .unwrap()
                        .reschedule_exact(task, applied_next, true),
                    Ok((true, None)) => self.remove_mlog_purge_task(task),
                    Ok((false, _)) | Err(_) => self
                        .mlog_purge
                        .lock()
                        .unwrap()
                        .reschedule_exact(task, local_next, false),
                }
            }
            Err(error) => {
                let retry_count = task.retry_count.fetch_add(1, Ordering::SeqCst) + 1;
                let next = add_duration(self.clock.now(), self.retry_delay(retry_count));
                self.mlog_purge
                    .lock()
                    .unwrap()
                    .reschedule_exact(task, next, false);
                log::warn!(
                    "purge MV log task failed, rescheduled for retry; mvlog_id={}; error={error}",
                    task.id
                );
            }
            Ok(None) => {
                task.retry_count.store(0, Ordering::SeqCst);
                self.remove_mlog_purge_task(task);
            }
            Ok(Some(next)) => {
                task.retry_count.store(0, Ordering::SeqCst);
                self.mlog_purge
                    .lock()
                    .unwrap()
                    .reschedule_exact(task, *next, true);
            }
        }
        self.wake();
    }

    fn remove_mview_task(&self, task: &Arc<MViewTask>) {
        let mut queue = self.mview_refresh.lock().unwrap();
        queue.remove_exact(task);
        self.metrics
            .mv_count
            .store(queue.len() as i64, Ordering::SeqCst);
    }

    fn remove_mlog_purge_task(&self, task: &Arc<MLogPurgeTask>) {
        let mut queue = self.mlog_purge.lock().unwrap();
        queue.remove_exact(task);
        self.metrics
            .mvlog_count
            .store(queue.len() as i64, Ordering::SeqCst);
    }

    pub(crate) fn build_mview_refresh_tasks(&self, mut tasks: BTreeMap<i64, MViewTask>) {
        let mut queue = self.mview_refresh.lock().unwrap();
        for (id, task) in &mut tasks {
            if let Some(existing) = queue.pending.get(id) {
                *existing.refresh_alert.lock().unwrap() =
                    std::mem::take(task.refresh_alert.get_mut().unwrap());
            }
        }
        queue.rebuild(tasks);
        self.metrics
            .mv_count
            .store(queue.len() as i64, Ordering::SeqCst);
    }

    pub(crate) fn build_mlog_purge_tasks(&self, tasks: BTreeMap<i64, MLogPurgeTask>) {
        let mut queue = self.mlog_purge.lock().unwrap();
        queue.rebuild(tasks);
        self.metrics
            .mvlog_count
            .store(queue.len() as i64, Ordering::SeqCst);
    }

    fn filter_unowned_tasks<T>(&self, tasks: &mut BTreeMap<i64, T>) {
        tasks.retain(|id, _| self.sch.available_int64(*id));
    }

    fn fetch_all_tidb_mv_log_purge(&self) -> Result<BTreeMap<i64, MLogPurgeTask>, String> {
        let started = self.clock.now();
        let result = self
            .helper
            .load_all_tidb_mv_log_purge(&self.ctx, self.session_pool.as_ref());
        self.helper.observe_task_duration(
            MV_FETCH_TYPE_MLOG_PURGE,
            if result.is_ok() {
                MV_DURATION_RESULT_SUCCESS
            } else {
                MV_DURATION_RESULT_FAILED
            },
            nanos_to_duration(self.clock.since(started)),
        );
        let mut tasks = result?;
        self.filter_unowned_tasks(&mut tasks);
        Ok(tasks)
    }

    fn fetch_all_tidb_mv_refresh(&self) -> Result<BTreeMap<i64, MViewTask>, String> {
        let started = self.clock.now();
        let result = self
            .helper
            .load_all_tidb_mv_refresh(&self.ctx, self.session_pool.as_ref());
        self.helper.observe_task_duration(
            MV_FETCH_TYPE_MVIEW_REFRESH,
            if result.is_ok() {
                MV_DURATION_RESULT_SUCCESS
            } else {
                MV_DURATION_RESULT_FAILED
            },
            nanos_to_duration(self.clock.since(started)),
        );
        let mut tasks = result?;
        self.filter_unowned_tasks(&mut tasks);
        Ok(tasks)
    }

    pub(crate) fn fetch_all_mv_meta(&self) -> Result<(), String> {
        let logs = self
            .fetch_all_tidb_mv_log_purge()
            .map_err(|error| format!("fetch mvlog purge metadata failed: {error}"))?;
        let views = self
            .fetch_all_tidb_mv_refresh()
            .map_err(|error| format!("fetch mview refresh metadata failed: {error}"))?;
        self.build_mlog_purge_tasks(logs);
        self.build_mview_refresh_tasks(views);
        self.last_meta_fetch_millis
            .store(to_millis(self.clock.now()), Ordering::SeqCst);
        Ok(())
    }

    fn refresh_alert_owners(&self) -> (bool, bool, bool) {
        let membership = self.sch.membership.read().unwrap();
        let checker = membership
            .server_ids
            .iter()
            .take(2)
            .any(|id| *id == membership.id);
        let metrics = membership.server_ids.first() == Some(&membership.id);
        let cleanup = !membership.id.is_empty()
            && !membership.servers.is_empty()
            && membership
                .hash
                .get_node(REFRESH_ALERT_CLEANUP_OWNER_KEY.as_bytes())
                == membership.id;
        (checker, metrics, cleanup)
    }

    pub(crate) fn maybe_scan_refresh_alerts(&self, now: Timestamp) {
        if self.next_refresh_alert_scan_millis.load(Ordering::SeqCst) > to_millis(now) {
            return;
        }
        self.next_refresh_alert_scan_millis.store(
            to_millis(add_duration(now, REFRESH_ALERT_SCAN_INTERVAL)),
            Ordering::SeqCst,
        );

        let (checker, metrics_owner, cleanup_owner) = self.refresh_alert_owners();
        if !metrics_owner {
            self.set_refresh_alert_counts(0, 0);
        }
        let scanned = if checker {
            match self
                .helper
                .load_all_tidb_mv_refresh(&self.ctx, self.session_pool.as_ref())
            {
                Ok(tasks) => {
                    self.scan_refresh_alerts(now, tasks, metrics_owner);
                    true
                }
                Err(error) => {
                    log::warn!("fetch all materialized view refresh alert tasks failed: {error}");
                    false
                }
            }
        } else {
            self.refresh_alerts.lock().unwrap().clear();
            false
        };
        if cleanup_owner
            && let Err(error) = self
                .helper
                .cleanup_stale_mv_refresh_alerts(&self.ctx, self.session_pool.as_ref())
            && !self.ctx.is_canceled()
        {
            log::warn!("cleanup stale mv refresh alerts failed: {error}");
        }
        if scanned {
            self.log_refresh_alerts(now);
        }
    }

    fn set_refresh_alert_counts(&self, warning: i64, overdue: i64) {
        self.metrics
            .refresh_warning_count
            .store(warning, Ordering::SeqCst);
        self.metrics
            .refresh_overdue_count
            .store(overdue, Ordering::SeqCst);
    }

    fn scan_refresh_alerts(
        &self,
        now: Timestamp,
        tasks: BTreeMap<i64, MViewTask>,
        metrics_owner: bool,
    ) {
        let (states, warning, overdue) = {
            let mut pending = self.refresh_alerts.lock().unwrap();
            pending.retain(|id, _| tasks.contains_key(id));
            for (id, task) in tasks {
                let next_refresh = task.next_refresh();
                let entry = pending.entry(id).or_default();
                entry.next_refresh = next_refresh;
                let metadata = task.refresh_alert.into_inner().unwrap();
                if metadata.identity.is_some() {
                    entry.metadata.identity = metadata.identity;
                }
                entry.metadata.last_success_read_tso = metadata.last_success_read_tso;
                entry.metadata.last_success_time = metadata.last_success_time;
                entry.metadata.persisted_alert_level = metadata.persisted_alert_level;
                entry.metadata.persisted_alert_snapshot_matches =
                    metadata.persisted_alert_snapshot_matches;
            }
            let mut states = Vec::new();
            let (mut warning, mut overdue) = (0, 0);
            for (&view_id, task) in pending.iter() {
                let Some(identity) = &task.metadata.identity else {
                    continue;
                };
                let level = classify_refresh_alert(now, task.metadata.last_success_time, identity);
                match level {
                    Some(RefreshAlertLevel::Warning) => warning += 1,
                    Some(RefreshAlertLevel::Overdue) => overdue += 1,
                    None => {}
                }
                let synced = (level, task.metadata.last_success_read_tso);
                let persisted_level = task.metadata.persisted_alert_level.as_deref();
                // Schedule DDL or another checker may change the persisted level or snapshot.
                // Resolved alerts do not require a matching snapshot because a retained refresh-
                // failure row may legitimately contain an older snapshot time.
                if task.last_synced_read_tso != Some(task.metadata.last_success_read_tso)
                    || persisted_level != level.map(RefreshAlertLevel::as_str)
                    || (level.is_some() && !task.metadata.persisted_alert_snapshot_matches)
                {
                    states.push((
                        RefreshAlertState {
                            view_id,
                            identity: identity.clone(),
                            last_success_time: task.metadata.last_success_time,
                            level,
                        },
                        synced,
                    ));
                }
            }
            (states, warning, overdue)
        };
        if metrics_owner {
            self.set_refresh_alert_counts(warning, overdue);
        }
        if states.is_empty() {
            return;
        }
        let changes = states
            .iter()
            .map(|(state, _)| state.clone())
            .collect::<Vec<_>>();
        match self.helper.sync_mv_refresh_alert_states(
            &self.ctx,
            self.session_pool.as_ref(),
            now,
            &changes,
        ) {
            Ok(()) => {
                let mut pending = self.refresh_alerts.lock().unwrap();
                for (state, synced) in states {
                    if let Some(task) = pending.get_mut(&state.view_id) {
                        task.last_synced_read_tso = Some(synced.1);
                        task.metadata.persisted_alert_level =
                            synced.0.map(|level| level.as_str().to_owned());
                        task.metadata.persisted_alert_snapshot_matches = synced.0.is_some();
                    }
                }
            }
            Err(error) if !self.ctx.is_canceled() => {
                log::warn!("sync mv refresh alert states failed: {error}")
            }
            Err(_) => {}
        }
    }

    fn log_refresh_alerts(&self, now: Timestamp) {
        let execution_states: BTreeMap<_, _> = self
            .mview_refresh
            .lock()
            .unwrap()
            .pending
            .iter()
            .map(|(&id, task)| {
                let running = task.schedule.lock().unwrap().order == MAX_NEXT_SCHEDULE_TS;
                (
                    id,
                    (
                        if running { "running" } else { "queued" },
                        task.retry_count(),
                    ),
                )
            })
            .collect();
        for (&id, task) in self.refresh_alerts.lock().unwrap().iter_mut() {
            let Some(identity) = &task.metadata.identity else {
                continue;
            };
            let Some(level) =
                classify_refresh_alert(now, task.metadata.last_success_time, identity)
            else {
                continue;
            };
            let tso = task.metadata.last_success_read_tso;
            if tso > 0 {
                if task.last_logged_overdue_tso == tso
                    || (level == RefreshAlertLevel::Warning && task.last_logged_warning_tso == tso)
                {
                    continue;
                }
                match level {
                    RefreshAlertLevel::Warning => task.last_logged_warning_tso = tso,
                    RefreshAlertLevel::Overdue => task.last_logged_overdue_tso = tso,
                }
            }
            let (state, retry_count) = execution_states.get(&id).copied().unwrap_or(("unknown", 0));
            log::error!(
                "Materialized_view_refresh_time_{} mview_id={id} schema={} mview={} next_refresh={} last_success_time={:?} alert_warning_sec={} alert_overdue_sec={} failed_retry_count={retry_count} state={state}",
                level.as_str(),
                identity.schema_name,
                identity.view_name,
                task.next_refresh,
                task.metadata.last_success_time,
                identity.warning_seconds,
                identity.overdue_seconds,
            );
        }
    }

    pub(crate) fn maybe_scan_log_accumulation(self: &Arc<Self>, now: Timestamp) {
        if self
            .next_log_accumulation_scan_millis
            .load(Ordering::SeqCst)
            > to_millis(now)
            || self
                .log_accumulation_scan_running
                .swap(true, Ordering::SeqCst)
        {
            return;
        }
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            let start = service.clock.now();
            let scan = catch_unwind(AssertUnwindSafe(|| {
                let pool = service.session_pool.as_ref();
                let mut tasks = service
                    .helper
                    .load_all_tidb_mv_log_accumulation_tasks(&service.ctx, pool)?;
                service.filter_unowned_tasks(&mut tasks);
                let counts = service.helper.load_tidb_mv_log_accumulation_row_counts(
                    &service.ctx,
                    pool,
                    &tasks,
                )?;
                Ok::<_, String>(
                    counts
                        .iter()
                        .filter(|(id, rows)| {
                            tasks.get(id).is_some_and(|task| **rows > task.alert_rows)
                        })
                        .count() as i64,
                )
            }));
            let result = match scan {
                Ok(Ok(count)) => {
                    service
                        .metrics
                        .log_accumulation_count
                        .store(count, Ordering::SeqCst);
                    MV_DURATION_RESULT_SUCCESS
                }
                Ok(Err(error)) => {
                    log::warn!("fetch mvlog accumulation counts failed: {error}");
                    MV_DURATION_RESULT_FAILED
                }
                Err(_) => {
                    log::error!("MVService mvlog accumulation scan panicked");
                    MV_DURATION_RESULT_FAILED
                }
            };
            service.next_log_accumulation_scan_millis.store(
                to_millis(add_duration(
                    service.clock.now(),
                    MLOG_ACCUMULATION_SCAN_INTERVAL,
                )),
                Ordering::SeqCst,
            );
            service
                .log_accumulation_scan_running
                .store(false, Ordering::SeqCst);
            service.helper.observe_task_duration(
                MV_FETCH_TYPE_MLOG_ACCUMULATION,
                result,
                nanos_to_duration(service.clock.since(start)),
            );
        });
    }

    pub(crate) fn maybe_scan_mlog_analyze(self: &Arc<Self>, now: Timestamp) {
        if self.next_mlog_analyze_scan_millis.load(Ordering::SeqCst) > to_millis(now)
            || self.mlog_analyze_scan_running.swap(true, Ordering::SeqCst)
        {
            return;
        }
        self.next_mlog_analyze_scan_millis.store(
            to_millis(add_duration(now, MLOG_ANALYZE_SCAN_INTERVAL)),
            Ordering::SeqCst,
        );
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            let started = service.clock.now();
            let scan = catch_unwind(AssertUnwindSafe(|| {
                let mut tasks = service.helper.load_all_tidb_mv_log_analyze_tasks(
                    &service.ctx,
                    service.session_pool.as_ref(),
                )?;
                service.filter_unowned_tasks(&mut tasks);
                service.analyze_mlogs(tasks);
                Ok::<(), String>(())
            }));
            let result = match scan {
                Ok(Ok(())) => MV_DURATION_RESULT_SUCCESS,
                Ok(Err(error)) => {
                    log::warn!("fetch mvlog analyze tasks failed: {error}");
                    MV_DURATION_RESULT_FAILED
                }
                Err(_) => {
                    log::error!("MVService mlog analyze scan panicked");
                    MV_DURATION_RESULT_FAILED
                }
            };
            service
                .mlog_analyze_scan_running
                .store(false, Ordering::SeqCst);
            service.helper.observe_task_duration(
                MV_FETCH_TYPE_MLOG_ANALYZE,
                result,
                nanos_to_duration(service.clock.since(started)),
            );
        });
    }

    pub(crate) fn maybe_gc_operation_history(self: &Arc<Self>, now: Timestamp) {
        if self.next_history_gc_millis.load(Ordering::SeqCst) > to_millis(now)
            || self.history_gc_running.swap(true, Ordering::SeqCst)
        {
            return;
        }
        if !self.sch.available_string(HISTORY_GC_OWNER_KEY) {
            self.history_gc_retry_count.store(0, Ordering::SeqCst);
            self.schedule_history_gc(now, self.server_refresh_interval);
            self.history_gc_running.store(false, Ordering::SeqCst);
            return;
        }
        let interval = self.history_gc_interval();
        let service = Arc::clone(self);
        std::thread::spawn(move || service.run_history_gc(now, interval));
    }

    fn run_history_gc(&self, now: Timestamp, interval: Duration) {
        let start = self.clock.now();
        let run = catch_unwind(AssertUnwindSafe(|| {
            let (refresh, purge) = self.history_gc_retentions();
            let pool = self.session_pool.as_ref();
            let tso = self.helper.current_tso(&self.ctx, pool).inspect_err(|_| {
                self.helper.observe_run_event(MV_RUN_EVENT_GET_TSO_ERROR);
            })?;
            self.helper
                .purge_mv_history_before_tso(&self.ctx, pool, tso, refresh, purge)
        }));
        let success = match run {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                log::warn!("GC MV/MVLOG operation history failed: {error}");
                false
            }
            Err(_) => {
                log::error!("MVService history GC panicked");
                false
            }
        };
        let delay = if success || self.ctx.is_canceled() {
            self.history_gc_retry_count.store(0, Ordering::SeqCst);
            interval
        } else {
            let retry = self.history_gc_retry_count.fetch_add(1, Ordering::SeqCst) + 1;
            if retry > HISTORY_GC_RETRY_MAX_ATTEMPTS {
                self.history_gc_retry_count.store(0, Ordering::SeqCst);
                interval
            } else {
                let base = self.basic_interval;
                let max = interval.min(Duration::from_secs(60)).max(base);
                calc_retry_delay(retry, base, max)
            }
        };
        self.schedule_history_gc(now, delay);
        self.history_gc_running.store(false, Ordering::SeqCst);
        self.helper.observe_task_duration(
            MV_TASK_DURATION_HISTORY_GC,
            if success {
                MV_DURATION_RESULT_SUCCESS
            } else {
                MV_DURATION_RESULT_FAILED
            },
            nanos_to_duration(self.clock.since(start)),
        );
    }

    fn schedule_history_gc(&self, now: Timestamp, delay: Duration) {
        self.next_history_gc_millis
            .store(to_millis(add_duration(now, delay)), Ordering::SeqCst);
    }

    pub(crate) fn reschedule_history_gc_earlier(&self, interval: Duration) {
        let desired = to_millis(add_duration(self.clock.now(), interval));
        let _ = self.next_history_gc_millis.fetch_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |current| (current <= 0 || desired < current).then_some(desired),
        );
    }

    pub fn notify_ddl_change(&self) {
        self.ddl_dirty.store(true, Ordering::SeqCst);
        self.wake();
    }

    pub fn run(self: &Arc<Self>) {
        if !self.sch.init() {
            self.helper.observe_run_event(MV_RUN_EVENT_INIT_FAILED);
            return;
        }
        struct ExecutorGuard<'a>(&'a MVService);
        impl Drop for ExecutorGuard<'_> {
            fn drop(&mut self) {
                self.0.close_task_executors();
            }
        }
        let executors = ExecutorGuard(self);
        self.run_task_executors();
        let mut last_server_refresh: Option<Timestamp> = None;
        let mut saw_initial_server_refresh = false;
        let mut next_maintenance = add_duration(self.clock.now(), self.basic_interval);
        let mut first_tick = true;

        while !self.ctx.is_canceled() {
            let now = self.clock.now();
            let schedule_delay = if first_tick {
                Duration::ZERO
            } else {
                duration_until(now, self.next_schedule_time(now))
            };
            first_tick = false;
            let schedule_rx = self.clock.after(schedule_delay);
            let maintenance_rx = self.clock.after(duration_until(now, next_maintenance));
            let cancel_rx = self.ctx.done();
            let mut ddl_dirty = false;
            let mut maintenance_tick = false;
            crossbeam_channel::select! {
                recv(schedule_rx) -> _ => {},
                recv(maintenance_rx) -> _ => maintenance_tick = true,
                recv(self.wake_rx) -> _ => {
                    ddl_dirty = self.ddl_dirty.swap(false, Ordering::SeqCst);
                },
                recv(cancel_rx) -> _ => break,
            }

            let now = self.clock.now();
            if maintenance_tick {
                self.helper.report_metrics(self.metrics_snapshot());
                self.maybe_gc_operation_history(now);
                self.maybe_scan_refresh_alerts(now);
                self.maybe_scan_log_accumulation(now);
                self.maybe_scan_mlog_analyze(now);
                next_maintenance = add_duration(now, self.basic_interval);
            }

            let server_refresh_due = last_server_refresh
                .is_none_or(|last| now - last >= self.server_refresh_interval.as_nanos() as i128);
            let mut server_changed = false;
            if server_refresh_due {
                match self.sch.refresh() {
                    Ok(changed) => {
                        if saw_initial_server_refresh && changed {
                            server_changed = true;
                            self.helper.observe_run_event(MV_RUN_EVENT_SERVER_CHANGED);
                        }
                        saw_initial_server_refresh = true;
                    }
                    Err(error) => {
                        self.helper
                            .observe_run_event(MV_RUN_EVENT_SERVER_REFRESH_ERROR);
                        log::warn!("refresh all TiDB server info failed: {error}");
                    }
                }
                last_server_refresh = Some(now);
            }

            let periodic_fetch = self.should_fetch_mv_meta(now);
            if ddl_dirty || server_changed || periodic_fetch {
                if ddl_dirty {
                    self.helper.observe_run_event(MV_RUN_EVENT_FETCH_BY_DDL);
                }
                if periodic_fetch {
                    self.helper
                        .observe_run_event(MV_RUN_EVENT_FETCH_BY_INTERVAL);
                }
                if let Err(error) = self.fetch_all_mv_meta() {
                    log::warn!("fetch materialized view metadata failed: {error}");
                    self.mark_fetch_failure(now, ddl_dirty || server_changed);
                }
            }

            let (purge, refresh) = self.fetch_exec_tasks(now);
            self.purge_mlogs(purge);
            self.refresh_mviews(refresh);
        }

        drop(executors);
        self.helper.report_metrics(self.metrics_snapshot());
    }

    pub(crate) fn mark_fetch_failure(&self, now: Timestamp, urgent: bool) {
        let fetch_interval = self.fetch_interval();
        if !urgent {
            self.last_meta_fetch_millis
                .store(to_millis(now), Ordering::SeqCst);
            return;
        }
        let mut retry_delay = self.basic_interval;
        if retry_delay.is_zero() {
            retry_delay = DEFAULT_MV_BASIC_INTERVAL;
        }
        retry_delay = retry_delay.min(fetch_interval);
        let synthetic = now + retry_delay.as_nanos() as i128 - fetch_interval.as_nanos() as i128;
        self.last_meta_fetch_millis
            .store(to_millis(synthetic), Ordering::SeqCst);
    }

    fn should_fetch_mv_meta(&self, now: Timestamp) -> bool {
        let last = self.last_meta_fetch_millis.load(Ordering::SeqCst);
        last == 0 || now - from_millis(last) >= self.fetch_interval().as_nanos() as i128
    }

    pub(crate) fn next_fetch_time(&self, now: Timestamp) -> Timestamp {
        let last = self.last_meta_fetch_millis.load(Ordering::SeqCst);
        if last == 0 {
            return now;
        }
        add_duration(from_millis(last), self.fetch_interval()).max(now)
    }

    fn next_due_time(&self) -> Option<Timestamp> {
        let refresh = self.mview_refresh.lock().unwrap().next_due();
        let purge = self.mlog_purge.lock().unwrap().next_due();
        match (refresh, purge) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn next_schedule_time(&self, now: Timestamp) -> Timestamp {
        let mut next = self.next_fetch_time(now);
        if let Some(due) = self.next_due_time() {
            next = next.min(due);
        }
        next.max(now)
    }

    #[cfg(test)]
    pub(crate) fn set_last_meta_fetch(&self, time: Timestamp) {
        self.last_meta_fetch_millis
            .store(to_millis(time), Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fetch_exec_tasks_for_test(
        &self,
        now: Timestamp,
    ) -> (Vec<Arc<MLogPurgeTask>>, Vec<Arc<MViewTask>>) {
        self.fetch_exec_tasks(now)
    }

    #[cfg(test)]
    pub(crate) fn execute_refresh_task_for_test(
        self: &Arc<Self>,
        task: Arc<MViewTask>,
    ) -> Result<(), String> {
        self.execute_refresh_task(task)
    }

    #[cfg(test)]
    pub(crate) fn execute_purge_task_for_test(
        self: &Arc<Self>,
        task: Arc<MLogPurgeTask>,
    ) -> Result<(), String> {
        self.execute_purge_task(task)
    }

    #[cfg(test)]
    pub(crate) fn analyze_mlogs_for_test(self: &Arc<Self>, tasks: BTreeMap<i64, MLogAnalyzeTask>) {
        self.analyze_mlogs(tasks);
    }

    #[cfg(test)]
    pub(crate) fn mlog_analyze_task_submitted_for_test(&self, id: i64) -> bool {
        self.mlog_analyze_tasks.lock().unwrap().contains(&id)
    }

    #[cfg(test)]
    pub(crate) fn pending_ids_for_test(&self) -> (Vec<i64>, Vec<i64>) {
        (
            self.mlog_purge
                .lock()
                .unwrap()
                .pending
                .keys()
                .copied()
                .collect(),
            self.mview_refresh
                .lock()
                .unwrap()
                .pending
                .keys()
                .copied()
                .collect(),
        )
    }
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        format!("{panic:?}")
    }
}

fn add_duration(time: Timestamp, duration: Duration) -> Timestamp {
    time.saturating_add(duration.as_nanos() as i128)
}

fn nanos_to_duration(nanos: i128) -> Duration {
    if nanos <= 0 {
        Duration::ZERO
    } else {
        Duration::from_nanos(nanos.min(u64::MAX as i128) as u64)
    }
}

fn duration_until(now: Timestamp, deadline: Timestamp) -> Duration {
    nanos_to_duration(deadline - now)
}

fn to_millis(time: Timestamp) -> i64 {
    (time / 1_000_000).clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

fn from_millis(time: i64) -> Timestamp {
    time as i128 * 1_000_000
}

fn classify_refresh_alert(
    now: Timestamp,
    last_success: Option<Timestamp>,
    identity: &RefreshAlertIdentity,
) -> Option<RefreshAlertLevel> {
    let elapsed = now - last_success?;
    let expired = |seconds| seconds > 0 && elapsed >= i128::from(seconds) * 1_000_000_000;
    if expired(identity.overdue_seconds) {
        Some(RefreshAlertLevel::Overdue)
    } else if expired(identity.warning_seconds) {
        Some(RefreshAlertLevel::Warning)
    } else {
        None
    }
}

#[cfg(test)]
#[path = "maintenance_test.rs"]
mod maintenance_test;
