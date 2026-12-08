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

#![allow(non_snake_case)]

use crate::{
    server_maintainer::{Cancellation, ServerDiscovery, ServerInfo},
    service::{
        MLogPurgeTask, MV_RUN_EVENT_FETCH_BY_DDL, MV_RUN_EVENT_SERVER_CHANGED,
        MV_RUN_EVENT_SERVER_REFRESH_ERROR, MVMetricsReporter, MVService, MVServiceMetricsSnapshot,
        MViewTask,
    },
    service_settings::Config,
    task_handler::{
        ERR_MV_LOG_PURGE_HANDLER_NOT_REGISTERED, ERR_MV_REFRESH_HANDLER_NOT_REGISTERED,
        ERR_MV_TASK_CANCELED_MANUALLY, MLogAnalyzeTask, MVTaskHandler, SessionPool,
    },
    time_proxy::{Timestamp, current_clock},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) struct MockSessionPool;
impl SessionPool for MockSessionPool {}

#[derive(Clone, Default)]
struct ManualResult {
    applied: bool,
    next: Option<Timestamp>,
    error: Option<String>,
}

pub(crate) struct TestHelper {
    refresh_result: Mutex<Result<Option<Timestamp>, String>>,
    purge_result: Mutex<Result<Option<Timestamp>, String>>,
    refresh_panic: AtomicBool,
    logs: Mutex<BTreeMap<i64, Timestamp>>,
    views: Mutex<BTreeMap<i64, Timestamp>>,
    fetch_views_error: Mutex<Option<String>>,
    analyze_tasks: Mutex<BTreeMap<i64, MLogAnalyzeTask>>,
    analyze_fetch_error: Mutex<Option<String>>,
    analyze_error: Mutex<Option<String>>,
    analyze_delay: Mutex<Duration>,
    pub(crate) analyze_fetch_calls: AtomicUsize,
    pub(crate) analyze_calls: Mutex<Vec<i64>>,
    pub(crate) fetch_logs_calls: AtomicUsize,
    pub(crate) fetch_views_calls: AtomicUsize,
    pub(crate) last_refresh_id: AtomicI64,
    pub(crate) last_purge_id: AtomicI64,
    refresh_manual: Mutex<ManualResult>,
    purge_manual: Mutex<ManualResult>,
    pub(crate) refresh_manual_calls: AtomicUsize,
    pub(crate) purge_manual_calls: AtomicUsize,
    server_responses: Mutex<VecDeque<Result<BTreeMap<String, ServerInfo>, String>>>,
    pub(crate) server_refresh_calls: AtomicUsize,
    durations: Mutex<BTreeMap<String, usize>>,
    events: Mutex<BTreeMap<String, usize>>,
}

impl Default for TestHelper {
    fn default() -> Self {
        Self {
            refresh_result: Mutex::new(Ok(None)),
            purge_result: Mutex::new(Ok(None)),
            refresh_panic: AtomicBool::new(false),
            logs: Mutex::new(BTreeMap::new()),
            views: Mutex::new(BTreeMap::new()),
            fetch_views_error: Mutex::new(None),
            analyze_tasks: Mutex::new(BTreeMap::new()),
            analyze_fetch_error: Mutex::new(None),
            analyze_error: Mutex::new(None),
            analyze_delay: Mutex::new(Duration::ZERO),
            analyze_fetch_calls: AtomicUsize::new(0),
            analyze_calls: Mutex::new(Vec::new()),
            fetch_logs_calls: AtomicUsize::new(0),
            fetch_views_calls: AtomicUsize::new(0),
            last_refresh_id: AtomicI64::new(0),
            last_purge_id: AtomicI64::new(0),
            refresh_manual: Mutex::new(ManualResult::default()),
            purge_manual: Mutex::new(ManualResult::default()),
            refresh_manual_calls: AtomicUsize::new(0),
            purge_manual_calls: AtomicUsize::new(0),
            server_responses: Mutex::new(VecDeque::new()),
            server_refresh_calls: AtomicUsize::new(0),
            durations: Mutex::new(BTreeMap::new()),
            events: Mutex::new(BTreeMap::new()),
        }
    }
}

impl TestHelper {
    pub(crate) fn set_refresh_result(&self, result: Result<Option<Timestamp>, String>) {
        *self.refresh_result.lock().unwrap() = result;
    }

    pub(crate) fn set_purge_result(&self, result: Result<Option<Timestamp>, String>) {
        *self.purge_result.lock().unwrap() = result;
    }

    pub(crate) fn set_metadata(
        &self,
        logs: BTreeMap<i64, Timestamp>,
        views: BTreeMap<i64, Timestamp>,
    ) {
        *self.logs.lock().unwrap() = logs;
        *self.views.lock().unwrap() = views;
    }

    pub(crate) fn set_analyze_tasks(&self, tasks: BTreeMap<i64, MLogAnalyzeTask>) {
        *self.analyze_tasks.lock().unwrap() = tasks;
    }

    pub(crate) fn set_analyze_fetch_error(&self, error: Option<String>) {
        *self.analyze_fetch_error.lock().unwrap() = error;
    }

    pub(crate) fn set_analyze_delay(&self, delay: Duration) {
        *self.analyze_delay.lock().unwrap() = delay;
    }

    fn set_server_responses(&self, responses: Vec<Result<BTreeMap<String, ServerInfo>, String>>) {
        *self.server_responses.lock().unwrap() = responses.into();
    }

    fn duration_count(&self, task_type: &str, result: &str) -> usize {
        self.durations
            .lock()
            .unwrap()
            .get(&format!("{task_type}/{result}"))
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn event_count(&self, event: &str) -> usize {
        self.events.lock().unwrap().get(event).copied().unwrap_or(0)
    }
}

impl ServerDiscovery for TestHelper {
    fn get_server_info(&self) -> Result<ServerInfo, String> {
        Ok(ServerInfo {
            id: "test-server".to_owned(),
            ..ServerInfo::default()
        })
    }

    fn get_all_server_info(
        &self,
        _ctx: &Cancellation,
    ) -> Result<BTreeMap<String, ServerInfo>, String> {
        self.server_refresh_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(result) = self.server_responses.lock().unwrap().pop_front() {
            return result;
        }
        Ok(single_server())
    }
}

impl MVTaskHandler for TestHelper {
    fn refresh_mv(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        mview_id: i64,
    ) -> Result<Option<Timestamp>, String> {
        self.last_refresh_id.store(mview_id, Ordering::SeqCst);
        if self.refresh_panic.load(Ordering::SeqCst) {
            panic!("mock refresh panic");
        }
        self.refresh_result.lock().unwrap().clone()
    }

    fn purge_mv_log(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        mlog_id: i64,
    ) -> Result<Option<Timestamp>, String> {
        self.last_purge_id.store(mlog_id, Ordering::SeqCst);
        self.purge_result.lock().unwrap().clone()
    }

    fn try_backoff_refresh_manual_cancel(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mview_id: i64,
        local_next: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        self.refresh_manual_calls.fetch_add(1, Ordering::SeqCst);
        let result = self.refresh_manual.lock().unwrap().clone();
        if let Some(error) = result.error {
            Err(error)
        } else {
            Ok((
                result.applied,
                if result.applied {
                    result.next
                } else {
                    Some(local_next)
                },
            ))
        }
    }

    fn try_backoff_purge_manual_cancel(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        _mlog_id: i64,
        local_next: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        self.purge_manual_calls.fetch_add(1, Ordering::SeqCst);
        let result = self.purge_manual.lock().unwrap().clone();
        if let Some(error) = result.error {
            Err(error)
        } else {
            Ok((
                result.applied,
                if result.applied {
                    result.next
                } else {
                    Some(local_next)
                },
            ))
        }
    }

    fn load_all_tidb_mv_log_purge(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogPurgeTask>, String> {
        self.fetch_logs_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .logs
            .lock()
            .unwrap()
            .iter()
            .map(|(id, next)| (*id, MLogPurgeTask::new(*id, *next)))
            .collect())
    }

    fn load_all_tidb_mv_refresh(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MViewTask>, String> {
        self.fetch_views_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.fetch_views_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(self
            .views
            .lock()
            .unwrap()
            .iter()
            .map(|(id, next)| (*id, MViewTask::new(*id, *next)))
            .collect())
    }

    fn load_all_tidb_mv_log_analyze_tasks(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogAnalyzeTask>, String> {
        self.analyze_fetch_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.analyze_fetch_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(self.analyze_tasks.lock().unwrap().clone())
    }

    fn analyze_mv_log(
        &self,
        _ctx: &Cancellation,
        _session_pool: &dyn SessionPool,
        mlog_id: i64,
    ) -> Result<(), String> {
        self.analyze_calls.lock().unwrap().push(mlog_id);
        let delay = *self.analyze_delay.lock().unwrap();
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        if let Some(error) = self.analyze_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(())
    }
}

impl MVMetricsReporter for TestHelper {
    fn report_metrics(&self, _snapshot: MVServiceMetricsSnapshot) {}

    fn observe_task_duration(&self, task_type: &str, result: &str, _duration: Duration) {
        *self
            .durations
            .lock()
            .unwrap()
            .entry(format!("{task_type}/{result}"))
            .or_default() += 1;
    }

    fn observe_run_event(&self, event_type: &str) {
        *self
            .events
            .lock()
            .unwrap()
            .entry(event_type.to_owned())
            .or_default() += 1;
    }
}

struct DefaultHelper;
impl ServerDiscovery for DefaultHelper {
    fn get_server_info(&self) -> Result<ServerInfo, String> {
        Ok(ServerInfo::default())
    }
    fn get_all_server_info(
        &self,
        _ctx: &Cancellation,
    ) -> Result<BTreeMap<String, ServerInfo>, String> {
        Ok(BTreeMap::new())
    }
}
impl MVTaskHandler for DefaultHelper {}
impl MVMetricsReporter for DefaultHelper {}

fn single_server() -> BTreeMap<String, ServerInfo> {
    BTreeMap::from([(
        "test-server".to_owned(),
        ServerInfo {
            id: "test-server".to_owned(),
            ..ServerInfo::default()
        },
    )])
}

pub(crate) fn make_service(helper: Arc<TestHelper>, config: Config) -> Arc<MVService> {
    MVService::new(
        Cancellation::default(),
        Arc::new(MockSessionPool),
        helper,
        config,
    )
}

pub(crate) fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "condition did not become true in time"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn start_service(service: Arc<MVService>) -> thread::JoinHandle<()> {
    thread::spawn(move || service.run())
}

#[test]
fn TestMVServiceDefaultTaskHandler() {
    let helper = DefaultHelper;
    let ctx = Cancellation::default();
    let pool = MockSessionPool;
    assert_eq!(
        helper.refresh_mv(&ctx, &pool, 1).unwrap_err(),
        ERR_MV_REFRESH_HANDLER_NOT_REGISTERED
    );
    assert_eq!(
        helper.purge_mv_log(&ctx, &pool, 1).unwrap_err(),
        ERR_MV_LOG_PURGE_HANDLER_NOT_REGISTERED
    );
}

#[test]
fn TestMVServiceUseInjectedTaskHandler() {
    let helper = Arc::new(TestHelper::default());
    let now = current_clock().now() / 1_000_000 * 1_000_000;
    helper.set_refresh_result(Ok(Some(now + 60_000_000_000)));
    helper.set_purge_result(Ok(Some(now + 120_000_000_000)));
    let service = make_service(helper.clone(), Config::default());
    assert_eq!(
        service
            .helper
            .refresh_mv(&service.ctx, service.session_pool.as_ref(), 2)
            .unwrap(),
        Some(now + 60_000_000_000)
    );
    assert_eq!(helper.last_refresh_id.load(Ordering::SeqCst), 2);
    assert_eq!(
        service
            .helper
            .purge_mv_log(&service.ctx, service.session_pool.as_ref(), 3)
            .unwrap(),
        Some(now + 120_000_000_000)
    );
    assert_eq!(helper.last_purge_id.load(Ordering::SeqCst), 3);
}

#[test]
fn TestMVServiceNotifyDDLChangeTriggersFetch() {
    let helper = Arc::new(TestHelper::default());
    let mut config = Config::default();
    config.fetch_interval = Duration::from_secs(60);
    config.basic_interval = Duration::from_millis(10);
    let service = make_service(helper.clone(), config);
    service.set_last_meta_fetch(current_clock().now());
    let run = start_service(service.clone());
    wait_until(|| helper.server_refresh_calls.load(Ordering::SeqCst) > 0);
    service.notify_ddl_change();
    wait_until(|| {
        helper.fetch_logs_calls.load(Ordering::SeqCst) > 0
            && helper.fetch_views_calls.load(Ordering::SeqCst) > 0
    });
    assert!(helper.event_count(MV_RUN_EVENT_FETCH_BY_DDL) > 0);
    service.ctx.cancel();
    run.join().unwrap();
}

#[test]
fn TestMVServiceServerRefreshWithoutPeriodicFetch() {
    let helper = Arc::new(TestHelper::default());
    helper.set_server_responses(vec![
        Ok(single_server()),
        Ok(BTreeMap::from([
            (
                "test-server".to_owned(),
                ServerInfo {
                    id: "test-server".to_owned(),
                    ..ServerInfo::default()
                },
            ),
            (
                "node-2".to_owned(),
                ServerInfo {
                    id: "node-2".to_owned(),
                    ..ServerInfo::default()
                },
            ),
        ])),
    ]);
    let mut config = Config::default();
    config.fetch_interval = Duration::from_secs(60);
    config.basic_interval = Duration::from_millis(5);
    config.server_refresh_interval = Duration::from_millis(10);
    let service = make_service(helper.clone(), config);
    service.set_last_meta_fetch(current_clock().now());
    let run = start_service(service.clone());
    wait_until(|| helper.server_refresh_calls.load(Ordering::SeqCst) >= 2);
    wait_until(|| helper.event_count(MV_RUN_EVENT_SERVER_CHANGED) > 0);
    wait_until(|| helper.fetch_logs_calls.load(Ordering::SeqCst) > 0);
    service.ctx.cancel();
    run.join().unwrap();

    let helper = Arc::new(TestHelper::default());
    helper.set_server_responses(vec![Err("refresh failed".to_owned())]);
    let mut config = Config::default();
    config.fetch_interval = Duration::from_secs(60);
    config.basic_interval = Duration::from_millis(5);
    let service = make_service(helper.clone(), config);
    service.set_last_meta_fetch(current_clock().now());
    let run = start_service(service.clone());
    wait_until(|| helper.event_count(MV_RUN_EVENT_SERVER_REFRESH_ERROR) > 0);
    assert_eq!(helper.fetch_logs_calls.load(Ordering::SeqCst), 0);
    service.ctx.cancel();
    run.join().unwrap();
}

#[test]
fn TestMVServiceMarkFetchFailureRetryCadence() {
    let helper = Arc::new(TestHelper::default());
    let mut config = Config::default();
    config.fetch_interval = Duration::from_secs(10);
    config.basic_interval = Duration::from_secs(2);
    let service = make_service(helper, config);
    let now = current_clock().now() / 1_000_000 * 1_000_000;
    service.mark_fetch_failure(now, false);
    assert_eq!(service.next_fetch_time(now), now + 10_000_000_000);
    service.mark_fetch_failure(now, true);
    assert_eq!(service.next_fetch_time(now), now + 2_000_000_000);
}

#[test]
fn TestMVServiceFetchAllMVMetaReportsDuration() {
    let helper = Arc::new(TestHelper::default());
    let service = make_service(helper.clone(), Config::default());
    service.sch.init();
    service.sch.refresh().unwrap();
    service.fetch_all_mv_meta().unwrap();
    assert_eq!(helper.duration_count("fetch_mlog", "success"), 1);
    assert_eq!(helper.duration_count("fetch_mviews", "success"), 1);
}

#[test]
fn TestMVServiceFetchAllMVMetaAvoidsPartialApplyOnFetchError() {
    let helper = Arc::new(TestHelper::default());
    helper.set_metadata(BTreeMap::from([(201, 20)]), BTreeMap::new());
    *helper.fetch_views_error.lock().unwrap() = Some("fetch views failed".to_owned());
    let service = make_service(helper.clone(), Config::default());
    service.build_mlog_purge_tasks(BTreeMap::from([(101, MLogPurgeTask::new(101, 10))]));
    service.build_mview_refresh_tasks(BTreeMap::from([(102, MViewTask::new(102, 10))]));
    assert!(service.fetch_all_mv_meta().is_err());
    assert_eq!(service.pending_ids_for_test(), (vec![101], vec![102]));
    assert_eq!(helper.duration_count("fetch_mlog", "success"), 1);
    assert_eq!(helper.duration_count("fetch_mviews", "failed"), 1);
}

#[test]
fn TestMVServiceTaskResult() {
    let helper = Arc::new(TestHelper::default());
    let service = make_service(helper.clone(), Config::default());
    let now = current_clock().now();
    helper.set_refresh_result(Ok(Some(now + 10_000_000_000)));
    service.build_mview_refresh_tasks(BTreeMap::from([(1, MViewTask::new(1, now))]));
    let (_, refresh) = service.fetch_exec_tasks_for_test(now);
    let refresh = refresh.into_iter().next().unwrap();
    service
        .execute_refresh_task_for_test(refresh.clone())
        .unwrap();
    assert_eq!(refresh.next_refresh(), now + 10_000_000_000);

    helper.set_purge_result(Ok(None));
    service.build_mlog_purge_tasks(BTreeMap::from([(2, MLogPurgeTask::new(2, now))]));
    let (purge, _) = service.fetch_exec_tasks_for_test(now);
    service
        .execute_purge_task_for_test(purge.into_iter().next().unwrap())
        .unwrap();
    assert_eq!(service.pending_task_counts().0, 0);

    helper.set_refresh_result(Err(ERR_MV_TASK_CANCELED_MANUALLY.to_owned()));
    *helper.refresh_manual.lock().unwrap() = ManualResult {
        applied: true,
        next: None,
        error: None,
    };
    service.build_mview_refresh_tasks(BTreeMap::from([(3, MViewTask::new(3, now))]));
    let (_, refresh) = service.fetch_exec_tasks_for_test(now);
    service
        .execute_refresh_task_for_test(refresh.into_iter().next().unwrap())
        .unwrap_err();
    assert_eq!(helper.refresh_manual_calls.load(Ordering::SeqCst), 1);
    assert!(!service.pending_ids_for_test().1.contains(&3));

    let expected_purge_next = now + 30_000_000_000;
    helper.set_purge_result(Err(ERR_MV_TASK_CANCELED_MANUALLY.to_owned()));
    *helper.purge_manual.lock().unwrap() = ManualResult {
        applied: true,
        next: Some(expected_purge_next),
        error: None,
    };
    service.build_mlog_purge_tasks(BTreeMap::from([(4, MLogPurgeTask::new(4, now))]));
    let (purge, _) = service.fetch_exec_tasks_for_test(now);
    let purge = purge.into_iter().next().unwrap();
    service
        .execute_purge_task_for_test(purge.clone())
        .unwrap_err();
    assert_eq!(helper.purge_manual_calls.load(Ordering::SeqCst), 1);
    assert_eq!(purge.next_purge(), expected_purge_next);
    assert_eq!(purge.retry_count(), 0);

    helper.set_purge_result(Err("purge failed".to_owned()));
    service.build_mlog_purge_tasks(BTreeMap::from([(5, MLogPurgeTask::new(5, now))]));
    let (purge, _) = service.fetch_exec_tasks_for_test(now);
    let purge = purge.into_iter().next().unwrap();
    service
        .execute_purge_task_for_test(purge.clone())
        .unwrap_err();
    assert_eq!(purge.retry_count(), 1);
    assert!(service.pending_ids_for_test().0.contains(&5));
}

#[test]
fn TestMVServiceExecuteTaskSkipWhenDeleted() {
    let helper = Arc::new(TestHelper::default());
    let service = make_service(helper.clone(), Config::default());
    let now = current_clock().now();
    service.build_mview_refresh_tasks(BTreeMap::from([(1, MViewTask::new(1, now))]));
    let (_, refresh) = service.fetch_exec_tasks_for_test(now);
    let refresh = refresh.into_iter().next().unwrap();
    service.build_mview_refresh_tasks(BTreeMap::new());
    service.execute_refresh_task_for_test(refresh).unwrap();
    assert_eq!(helper.last_refresh_id.load(Ordering::SeqCst), 0);

    helper.refresh_panic.store(true, Ordering::SeqCst);
    service.build_mview_refresh_tasks(BTreeMap::from([(2, MViewTask::new(2, now))]));
    let (_, refresh) = service.fetch_exec_tasks_for_test(now);
    let refresh = refresh.into_iter().next().unwrap();
    let error = service
        .execute_refresh_task_for_test(refresh.clone())
        .unwrap_err();
    assert!(error.contains("refresh MV task panicked"));
    assert_eq!(refresh.retry_count(), 1);
    assert_eq!(helper.duration_count("mv_refresh", "failed"), 1);
}
