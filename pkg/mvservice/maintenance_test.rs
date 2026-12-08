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
use crate::{
    task_handler::MLogAccumulationTask,
    task_handler_test::{MockSessionPool, wait_until},
    time_proxy::unix,
};
use std::sync::{atomic::AtomicUsize, mpsc};

type AlertMetadata = (
    Option<RefreshAlertIdentity>,
    u64,
    Option<Timestamp>,
    Option<String>,
    bool,
);

#[derive(Default)]
struct MaintenanceHelper {
    metadata: Mutex<BTreeMap<i64, AlertMetadata>>,
    loads: AtomicUsize,
    sync_attempts: AtomicUsize,
    syncs: Mutex<Vec<Vec<RefreshAlertState>>>,
    fail_sync: AtomicBool,
    cleanups: AtomicUsize,
    logs: Mutex<BTreeMap<i64, MLogAccumulationTask>>,
    counted: Mutex<Vec<i64>>,
    counts: Mutex<BTreeMap<i64, u64>>,
    count_gate: Mutex<Option<mpsc::Receiver<()>>>,
    fail_count: AtomicBool,
    fail_log_load: AtomicBool,
    panic_count: AtomicBool,
    tso_error: AtomicBool,
    purge_error: AtomicBool,
    purge_panic: AtomicBool,
    purges: Mutex<Vec<(u64, Duration, Duration)>>,
    events: Mutex<Vec<String>>,
    durations: Mutex<Vec<(String, String)>>,
}

impl ServerDiscovery for MaintenanceHelper {
    fn get_server_info(&self) -> Result<ServerInfo, String> {
        Ok(ServerInfo {
            id: "a".to_owned(),
            ..Default::default()
        })
    }

    fn get_all_server_info(
        &self,
        _: &Cancellation,
    ) -> Result<BTreeMap<String, ServerInfo>, String> {
        Ok(BTreeMap::from([("a".into(), self.get_server_info()?)]))
    }
}

impl MVMetricsReporter for MaintenanceHelper {
    fn observe_task_duration(&self, kind: &str, result: &str, _: Duration) {
        self.durations
            .lock()
            .unwrap()
            .push((kind.to_owned(), result.to_owned()));
    }

    fn observe_run_event(&self, event: &str) {
        self.events.lock().unwrap().push(event.to_owned());
    }
}

impl MVTaskHandler for MaintenanceHelper {
    fn load_all_tidb_mv_refresh(
        &self,
        _: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MViewTask>, String> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .metadata
            .lock()
            .unwrap()
            .iter()
            .map(|(&id, (metadata, tso, time, level, snapshot_matches))| {
                (
                    id,
                    MViewTask::new(id, unix(100_000, 0))
                        .with_refresh_alert_metadata(metadata.clone(), *tso, *time)
                        .with_persisted_refresh_alert_state(level.clone(), *snapshot_matches),
                )
            })
            .collect())
    }

    fn sync_mv_refresh_alert_states(
        &self,
        _: &Cancellation,
        _: &dyn SessionPool,
        _: Timestamp,
        states: &[RefreshAlertState],
    ) -> Result<(), String> {
        self.sync_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_sync.load(Ordering::SeqCst) {
            return Err("sync failed".to_owned());
        }
        self.syncs.lock().unwrap().push(states.to_vec());
        let mut metadata = self.metadata.lock().unwrap();
        for state in states {
            if let Some(task) = metadata.get_mut(&state.view_id) {
                task.3 = state.level.map(|level| level.as_str().to_owned());
                task.4 = state.level.is_some();
            }
        }
        Ok(())
    }

    fn cleanup_stale_mv_refresh_alerts(
        &self,
        _: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<(), String> {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn load_all_tidb_mv_log_accumulation_tasks(
        &self,
        _: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogAccumulationTask>, String> {
        if self.fail_log_load.load(Ordering::SeqCst) {
            return Err("load failed".to_owned());
        }
        Ok(self.logs.lock().unwrap().clone())
    }

    fn load_tidb_mv_log_accumulation_row_counts(
        &self,
        _: &Cancellation,
        _: &dyn SessionPool,
        tasks: &BTreeMap<i64, MLogAccumulationTask>,
    ) -> Result<BTreeMap<i64, u64>, String> {
        self.counted.lock().unwrap().extend(tasks.keys().copied());
        let gate = self.count_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        if self.fail_count.load(Ordering::SeqCst) {
            return Err("count failed".to_owned());
        }
        assert!(!self.panic_count.load(Ordering::SeqCst), "count panic");
        Ok(self.counts.lock().unwrap().clone())
    }

    fn current_tso(&self, _: &Cancellation, _: &dyn SessionPool) -> Result<u64, String> {
        if self.tso_error.load(Ordering::SeqCst) {
            Err("tso failed".into())
        } else {
            Ok(12345678)
        }
    }

    fn purge_mv_history_before_tso(
        &self,
        _: &Cancellation,
        _: &dyn SessionPool,
        tso: u64,
        refresh: Duration,
        purge: Duration,
    ) -> Result<(), String> {
        assert!(!self.purge_panic.load(Ordering::SeqCst), "purge panic");
        self.purges.lock().unwrap().push((tso, refresh, purge));
        if self.purge_error.load(Ordering::SeqCst) {
            return Err("purge failed".into());
        }
        Ok(())
    }
}

fn setup(config: Config) -> (Arc<MVService>, Arc<MaintenanceHelper>) {
    let helper = Arc::new(MaintenanceHelper::default());
    let service = MVService::new(
        Cancellation::default(),
        Arc::new(MockSessionPool),
        helper.clone(),
        config,
    );
    assert!(service.sch.init());
    service.sch.refresh().unwrap();
    (service, helper)
}

fn set_members(service: &MVService, id: &str, ids: &[&str], hash_ids: &[&str]) {
    let mut membership = service.sch.membership.write().unwrap();
    membership.id = id.to_owned();
    membership.server_ids = ids.iter().map(|id| (*id).to_owned()).collect();
    membership.servers = ids
        .iter()
        .map(|id| ((*id).to_owned(), ServerInfo::default()))
        .collect();
    membership.hash.rebuild(hash_ids.iter().copied());
}

fn identity() -> RefreshAlertIdentity {
    RefreshAlertIdentity {
        schema_name: "test".into(),
        view_name: "view".into(),
        warning_seconds: 30,
        overdue_seconds: 90,
    }
}

fn scan_refresh_alerts_now(service: &MVService, now: Timestamp) {
    service
        .next_refresh_alert_scan_millis
        .store(0, Ordering::SeqCst);
    service.maybe_scan_refresh_alerts(now);
}

#[test]
#[allow(non_snake_case)]
fn TestMVServiceMaybeLogRefreshAlertTasksSyncsAlertStates() {
    let (service, helper) = setup(Config::default());
    let last_success = unix(1_000, 0);
    helper.metadata.lock().unwrap().insert(
        301,
        (Some(identity()), 123, Some(last_success), None, false),
    );

    scan_refresh_alerts_now(&service, unix(1_040, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(service.metrics_snapshot().refresh_warning_count, 1);

    scan_refresh_alerts_now(&service, unix(1_040, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);

    {
        let mut metadata = helper.metadata.lock().unwrap();
        metadata.get_mut(&301).unwrap().3 = Some("overdue".to_owned());
    }
    scan_refresh_alerts_now(&service, unix(1_100, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(service.metrics_snapshot().refresh_warning_count, 0);
    assert_eq!(service.metrics_snapshot().refresh_overdue_count, 1);

    {
        let mut metadata = helper.metadata.lock().unwrap();
        let task = metadata.get_mut(&301).unwrap();
        task.3 = None;
        task.4 = false;
    }
    helper.fail_sync.store(true, Ordering::SeqCst);
    scan_refresh_alerts_now(&service, unix(1_100, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(helper.metadata.lock().unwrap()[&301].3, None);

    helper.fail_sync.store(false, Ordering::SeqCst);
    scan_refresh_alerts_now(&service, unix(1_100, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        helper.metadata.lock().unwrap()[&301].3.as_deref(),
        Some("overdue")
    );

    scan_refresh_alerts_now(&service, unix(1_100, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 3);
}

#[test]
#[allow(non_snake_case)]
fn TestMVServiceMaybeLogRefreshAlertTasksResyncsWhenLastSuccessReadTSOChanges() {
    let (service, helper) = setup(Config::default());
    helper.metadata.lock().unwrap().insert(
        501,
        (Some(identity()), 123, Some(unix(1_000, 0)), None, false),
    );
    let now = unix(1_040, 0);

    scan_refresh_alerts_now(&service, now);
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);

    {
        let mut metadata = helper.metadata.lock().unwrap();
        let task = metadata.get_mut(&501).unwrap();
        task.1 = 124;
        task.2 = Some(unix(1_005, 0));
        task.3 = Some("warning".to_owned());
        task.4 = false;
    }
    helper.fail_sync.store(true, Ordering::SeqCst);
    scan_refresh_alerts_now(&service, now);
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 2);
    {
        let pending = service.refresh_alerts.lock().unwrap();
        assert_eq!(pending[&501].last_synced_read_tso, Some(123));
        assert!(!pending[&501].metadata.persisted_alert_snapshot_matches);
    }

    helper.fail_sync.store(false, Ordering::SeqCst);
    scan_refresh_alerts_now(&service, now);
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 3);
    {
        let pending = service.refresh_alerts.lock().unwrap();
        assert_eq!(pending[&501].last_synced_read_tso, Some(124));
        assert!(pending[&501].metadata.persisted_alert_snapshot_matches);
    }

    scan_refresh_alerts_now(&service, now);
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 3);
}

#[test]
#[allow(non_snake_case)]
fn TestMVServiceBuildMVRefreshTasksDoesNotDeleteAlertsOnTemporaryMetadataMiss() {
    let (service, helper) = setup(Config::default());
    helper
        .metadata
        .lock()
        .unwrap()
        .insert(602, (Some(identity()), 123, Some(unix(1, 0)), None, false));

    scan_refresh_alerts_now(&service, unix(100, 0));
    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);
    helper.metadata.lock().unwrap().get_mut(&602).unwrap().0 = None;
    scan_refresh_alerts_now(&service, unix(100, 0));

    assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);
    let pending = service.refresh_alerts.lock().unwrap();
    assert_eq!(pending[&602].metadata.identity, Some(identity()));
    assert_eq!(pending[&602].last_synced_read_tso, Some(123));
}

#[test]
#[allow(non_snake_case)]
fn TestMVServiceRefreshAlertRestoresMissingPersistedState() {
    for (level, last_success) in [("warning", unix(1_060, 0)), ("overdue", unix(1_000, 0))] {
        for missing in ["alert", "snapshot_time", "current_snapshot_time"] {
            let (service, helper) = setup(Config::default());
            helper.metadata.lock().unwrap().insert(
                101,
                (
                    Some(identity()),
                    123,
                    Some(last_success),
                    Some(level.to_owned()),
                    true,
                ),
            );
            let now = unix(1_100, 0);

            scan_refresh_alerts_now(&service, now);
            assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 1);

            {
                let mut metadata = helper.metadata.lock().unwrap();
                let task = metadata.get_mut(&101).unwrap();
                match missing {
                    "alert" => {
                        task.3 = None;
                        task.4 = false;
                    }
                    "snapshot_time" | "current_snapshot_time" => task.4 = false,
                    _ => unreachable!(),
                }
            }
            scan_refresh_alerts_now(&service, now);
            assert_eq!(
                helper.sync_attempts.load(Ordering::SeqCst),
                2,
                "level={level} missing={missing}"
            );
            assert_eq!(
                helper.metadata.lock().unwrap()[&101].3.as_deref(),
                Some(level)
            );
            assert!(helper.metadata.lock().unwrap()[&101].4);

            scan_refresh_alerts_now(&service, now);
            assert_eq!(helper.sync_attempts.load(Ordering::SeqCst), 2);
        }
    }
}

#[test]
fn commit_cf72743_refresh_alert_levels_scan_interval_and_tso_deduplication() {
    let (service, helper) = setup(Config::default());
    let last_success = unix(1_000, 0);
    helper.metadata.lock().unwrap().insert(
        101,
        (Some(identity()), 123, Some(last_success), None, false),
    );
    for (seconds, warning, overdue, expected_syncs) in [
        (1_000, 0, 0, 1),
        (1_029, 0, 0, 1),
        (1_030, 1, 0, 2),
        (1_060, 1, 0, 2),
        (1_090, 0, 1, 3),
        (1_120, 0, 1, 3),
    ] {
        service.maybe_scan_refresh_alerts(unix(seconds, 0));
        let snapshot = service.metrics_snapshot();
        assert_eq!(
            (
                snapshot.refresh_warning_count,
                snapshot.refresh_overdue_count
            ),
            (warning, overdue)
        );
        assert_eq!(helper.syncs.lock().unwrap().len(), expected_syncs);
    }
    assert_eq!(helper.loads.load(Ordering::SeqCst), 5);
    let syncs = helper.syncs.lock().unwrap();
    assert_eq!(syncs[0][0].level, None);
    assert_eq!(syncs[1][0].level, Some(RefreshAlertLevel::Warning));
    assert_eq!(syncs[2][0].level, Some(RefreshAlertLevel::Overdue));
    drop(syncs);
    let pending = service.refresh_alerts.lock().unwrap();
    assert_eq!(pending[&101].last_logged_warning_tso, 123);
    assert_eq!(pending[&101].last_logged_overdue_tso, 123);
    drop(pending);
    helper.metadata.lock().unwrap().get_mut(&101).unwrap().1 = 124;
    service.maybe_scan_refresh_alerts(unix(1_150, 0));
    assert_eq!(helper.syncs.lock().unwrap().len(), 4);
    assert_eq!(
        service.refresh_alerts.lock().unwrap()[&101].last_logged_overdue_tso,
        124
    );
}

#[test]
fn commit_cf72743_refresh_alert_sync_failure_unresolved_metadata_and_cleanup() {
    let (service, helper) = setup(Config::default());
    helper
        .metadata
        .lock()
        .unwrap()
        .insert(101, (Some(identity()), 99, Some(unix(1, 0)), None, false));
    helper.fail_sync.store(true, Ordering::SeqCst);
    service.maybe_scan_refresh_alerts(unix(100, 0));
    assert!(helper.syncs.lock().unwrap().is_empty());
    assert_eq!(service.metrics_snapshot().refresh_overdue_count, 1);
    helper.fail_sync.store(false, Ordering::SeqCst);
    service.maybe_scan_refresh_alerts(unix(130, 0));
    assert_eq!(helper.syncs.lock().unwrap().len(), 1);
    helper.metadata.lock().unwrap().get_mut(&101).unwrap().0 = None;
    service.build_mview_refresh_tasks(BTreeMap::new());
    service.maybe_scan_refresh_alerts(unix(160, 0));
    assert_eq!(helper.syncs.lock().unwrap().len(), 1);
    assert_eq!(service.metrics_snapshot().refresh_overdue_count, 0);
    helper.metadata.lock().unwrap().clear();
    service.maybe_scan_refresh_alerts(unix(190, 0));
    assert_eq!(helper.syncs.lock().unwrap().len(), 1);
    assert_eq!(helper.cleanups.load(Ordering::SeqCst), 4);
}

#[test]
fn commit_cf72743_refresh_alert_global_checker_metrics_and_cleanup_owners() {
    for (id, checker, metrics_owner, cleanup) in [
        ("a", true, true, false),
        ("b", true, false, false),
        ("c", false, false, true),
    ] {
        let (service, helper) = setup(Config::default());
        set_members(&service, id, &["a", "b", "c"], &["c"]);
        helper
            .metadata
            .lock()
            .unwrap()
            .insert(101, (Some(identity()), 1, Some(unix(1, 0)), None, false));
        assert!(!service.sch.available_int64(101) || id == "c");
        service.maybe_scan_refresh_alerts(unix(100, 0));
        assert_eq!(helper.syncs.lock().unwrap().len(), usize::from(checker));
        assert_eq!(
            service.metrics_snapshot().refresh_overdue_count,
            i64::from(metrics_owner)
        );
        assert_eq!(helper.cleanups.load(Ordering::SeqCst), usize::from(cleanup));
    }
}

#[test]
fn commit_cf72743_accumulation_strict_threshold_nonoverlap_and_failure_preserve_metric() {
    let (service, helper) = setup(Config::default());
    let ring = ["a", "b"];
    set_members(&service, "a", &ring, &ring);
    let mut owned = (1..).filter(|id| service.sch.available_int64(*id));
    let equal = owned.next().unwrap();
    let over = owned.next().unwrap();
    let other = (1..).find(|id| !service.sch.available_int64(*id)).unwrap();
    for id in [equal, over, other] {
        helper.logs.lock().unwrap().insert(
            id,
            MLogAccumulationTask {
                schema_name: "test".into(),
                log_name: format!("log_{id}"),
                alert_rows: 10,
            },
        );
    }
    *helper.counts.lock().unwrap() = BTreeMap::from([(equal, 10), (over, 11), (other, 100)]);
    let (release, gate) = mpsc::channel();
    *helper.count_gate.lock().unwrap() = Some(gate);
    let now = service.clock.now();
    service.maybe_scan_log_accumulation(now);
    wait_until(|| helper.counted.lock().unwrap().len() == 2);
    service.maybe_scan_log_accumulation(now);
    assert!(service.log_accumulation_scan_running.load(Ordering::SeqCst));
    assert_eq!(helper.counted.lock().unwrap().as_slice(), [equal, over]);
    release.send(()).unwrap();
    wait_until(|| !service.log_accumulation_scan_running.load(Ordering::SeqCst));
    assert_eq!(service.metrics_snapshot().log_accumulation_count, 1);
    assert!(
        service
            .next_log_accumulation_scan_millis
            .load(Ordering::SeqCst)
            > to_millis(now)
    );
    service.maybe_scan_log_accumulation(now);
    assert!(!service.log_accumulation_scan_running.load(Ordering::SeqCst));

    for failure in [
        &helper.fail_log_load,
        &helper.fail_count,
        &helper.panic_count,
    ] {
        failure.store(true, Ordering::SeqCst);
        service.maybe_scan_log_accumulation(add_duration(now, Duration::from_secs(1800)));
        wait_until(|| !service.log_accumulation_scan_running.load(Ordering::SeqCst));
        assert_eq!(service.metrics_snapshot().log_accumulation_count, 1);
        failure.store(false, Ordering::SeqCst);
    }
    wait_until(|| {
        helper
            .durations
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, result)| {
                kind == MV_FETCH_TYPE_MLOG_ACCUMULATION && result == MV_DURATION_RESULT_FAILED
            })
            .count()
            == 3
    });
}

#[test]
fn commit_cf72743_history_gc_configuration_and_retry_schedule() {
    let (service, helper) = setup(Config {
        basic_interval: Duration::from_secs(3),
        ..Config::default()
    });
    assert_eq!(
        service.history_gc_retentions(),
        (
            DEFAULT_MV_HISTORY_GC_RETENTION,
            DEFAULT_MV_HISTORY_GC_RETENTION
        )
    );
    assert_eq!(service.history_gc_interval(), Duration::from_secs(1200));
    assert!(
        service
            .set_mlog_purge_hist_retention(Duration::ZERO)
            .is_err()
    );
    assert!(
        service
            .set_mview_refresh_hist_retention(Duration::from_micros(1))
            .is_err()
    );
    service
        .set_mview_refresh_hist_retention(Duration::from_millis(1))
        .unwrap();
    let early = service.next_history_gc_millis.load(Ordering::SeqCst);
    assert_eq!(service.history_gc_interval(), Duration::from_secs(1));
    service
        .set_mview_refresh_hist_retention(Duration::from_secs(1000))
        .unwrap();
    service
        .set_mlog_purge_hist_retention(Duration::from_secs(2000))
        .unwrap();
    assert_eq!(service.next_history_gc_millis.load(Ordering::SeqCst), early);
    assert_eq!(service.history_gc_interval(), Duration::from_secs(10));
    helper.tso_error.store(true, Ordering::SeqCst);
    let now = unix(100, 0);
    for delay in [3, 6, 12, 24, 40, 40, 40, 40, 40] {
        service.run_history_gc(now, Duration::from_secs(40));
        assert_eq!(
            service.next_history_gc_millis.load(Ordering::SeqCst),
            to_millis(unix(100 + delay, 0))
        );
    }
    assert_eq!(service.history_gc_retry_count.load(Ordering::SeqCst), 0);
    assert!(helper.purges.lock().unwrap().is_empty());
}

#[test]
fn commit_cf72743_history_gc_skips_non_owner_and_reports_errors_and_panic() {
    let (service, helper) = setup(Config::default());
    set_members(&service, "a", &["a", "b"], &["b"]);
    let now = service.clock.now();
    service
        .next_history_gc_millis
        .store(to_millis(now), Ordering::SeqCst);
    service.maybe_gc_operation_history(now);
    assert_eq!(
        service.next_history_gc_millis.load(Ordering::SeqCst),
        to_millis(add_duration(now, service.server_refresh_interval))
    );
    assert!(helper.purges.lock().unwrap().is_empty());
    assert!(helper.durations.lock().unwrap().is_empty());

    set_members(&service, "a", &["a", "b"], &["a"]);
    for flag in [&helper.tso_error, &helper.purge_error, &helper.purge_panic] {
        flag.store(true, Ordering::SeqCst);
        service
            .next_history_gc_millis
            .store(to_millis(now), Ordering::SeqCst);
        service.maybe_gc_operation_history(now);
        wait_until(|| !service.history_gc_running.load(Ordering::SeqCst));
        flag.store(false, Ordering::SeqCst);
    }
    service
        .next_history_gc_millis
        .store(to_millis(now), Ordering::SeqCst);
    service.maybe_gc_operation_history(now);
    wait_until(|| helper.durations.lock().unwrap().len() == 4);
    assert_eq!(helper.events.lock().unwrap().as_slice(), ["get_tso_error"]);
    assert_eq!(helper.purges.lock().unwrap().len(), 2);
    assert_eq!(
        helper
            .durations
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, result)| {
                kind == MV_TASK_DURATION_HISTORY_GC && result == MV_DURATION_RESULT_FAILED
            })
            .count(),
        3
    );
    assert_eq!(service.history_gc_retry_count.load(Ordering::SeqCst), 0);
}

#[test]
fn commit_cf72743_maintenance_timer_triggers_history_gc() {
    let (service, helper) = setup(Config {
        basic_interval: Duration::from_millis(10),
        mview_refresh_hist_retention: Duration::from_millis(1),
        mlog_purge_hist_retention: Duration::from_secs(120),
        ..Config::default()
    });
    let runner = service.clone();
    let worker = std::thread::spawn(move || runner.run());
    wait_until(|| !helper.purges.lock().unwrap().is_empty());
    service.ctx.cancel();
    worker.join().unwrap();
    assert_eq!(
        helper.purges.lock().unwrap().as_slice(),
        [(12345678, Duration::from_millis(1), Duration::from_secs(120))]
    );
}
