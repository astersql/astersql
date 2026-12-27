// Copyright 2026 AsterSQL.
// Copyright 2017 PingCAP, Inc.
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

// GC Worker（垃圾回收工作线程）测试与 Go 参考用例占位。
//
// 可执行部分校验 store 引擎过滤（TiKV / TiFlash / Tombstone）以及 DeleteRange
// 并发度计算；其后大块 `/* ... */` 保留 Go 侧 mock suite、ResolveLock、
// Safe Point（安全点）、Placement/Label 规则等完整测试源码，供迁移对照。

// mockGCWorkerLockResolver 对应 Go 的同名 struct，字段顺序与嵌入类型保持原样，便于人工核对测试 fixture。
// pub struct mockGCWorkerLockResolver {
//     tikv::RegionLockResolver
//     tikvStore         tikv::Storage
//     scanLocks         func([]*txnlock::Lock, []byte) ([]*txnlock::Lock, *tikv::KeyLocation)
//     batchResolveLocks func([]*txnlock::Lock, *tikv::KeyLocation) (*tikv::KeyLocation, error)
// }
// */
use crate::calculate_delete_range_concurrency;
use crate::gc_worker::{
    DelRangeTask, GCError, GCResult, GCSession, GCWorker, GCWorkerRuntime, KeyRange, KeyspaceInfo,
    SafePointAdvance, StoreInfo, StoreState, gcConcurrency, needsGCOperationForStore,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// 构造固定 ID 的 StoreInfo 测试夹具。
fn store(state: StoreState, engine: &str) -> StoreInfo {
    StoreInfo {
        id: 42,
        address: "127.0.0.1:20160".into(),
        state,
        engine: engine.into(),
    }
}

#[test]
/// 校验仅对存活 TiKV store 执行 GC；TiFlash / Tombstone 应跳过。
fn store_filter_matches_tikv_tiflash_and_tombstone_rules() {
    assert!(needsGCOperationForStore(&store(StoreState::Up, "tikv")).unwrap());
    assert!(needsGCOperationForStore(&store(StoreState::Up, "")).unwrap());
    assert!(!needsGCOperationForStore(&store(StoreState::Up, "tiflash")).unwrap());
    assert!(!needsGCOperationForStore(&store(StoreState::Up, "tiflash_compute")).unwrap());
    assert!(!needsGCOperationForStore(&store(StoreState::Tombstone, "tikv")).unwrap());
}

#[test]
/// 未知引擎不得静默跳过，须返回明确错误以便发现配置问题。
fn unknown_live_store_engine_is_not_silently_skipped() {
    let error = needsGCOperationForStore(&store(StoreState::Offline, "custom"))
        .expect_err("unknown engine must fail GC store discovery");
    assert!(error.to_string().contains("unsupported store engine"));
    assert!(error.to_string().contains("storeID 42"));
}

#[test]
/// 对照 Go：自动模式与固定并发上限下的 DeleteRange 并发度公式。
fn delete_range_concurrency_preserves_go_auto_and_fixed_modes() {
    assert_eq!(1, calculate_delete_range_concurrency(2, true, 0));
    assert_eq!(2, calculate_delete_range_concurrency(8, true, 200_000));
    assert_eq!(2, calculate_delete_range_concurrency(8, false, 1));
    assert_eq!(32, calculate_delete_range_concurrency(128, false, 1));
}

#[test]
/// Go `time.ParseDuration` accepts decimal and compound durations.
fn go_duration_parser_accepts_compound_and_fractional_values() {
    assert_eq!(
        std::time::Duration::from_secs(5_400),
        super::gc_worker::parse_duration("1h30m").unwrap()
    );
    assert_eq!(
        std::time::Duration::from_millis(1500),
        super::gc_worker::parse_duration("1.5s").unwrap()
    );
}

#[test]
fn gc_duration_persistence_matches_go_format() {
    assert_eq!(
        "1h30m0s",
        super::gc_worker::format_duration(Duration::from_secs(5_400))
    );
    assert_eq!(
        "1.5s",
        super::gc_worker::format_duration(Duration::from_millis(1_500))
    );
}

#[test]
fn gc_time_persistence_matches_go_format_and_timezone_parsing() {
    assert_eq!(
        "19700101-00:00:00.000 +0000",
        super::gc_worker::format_system_time(SystemTime::UNIX_EPOCH)
    );
    assert_eq!(
        SystemTime::UNIX_EPOCH,
        super::gc_worker::parse_system_time("19700101-08:00:00.000 +0800").unwrap()
    );
    assert_eq!(
        SystemTime::UNIX_EPOCH,
        super::gc_worker::parse_system_time("19700101-08:00:00 +0800 CST").unwrap()
    );
    let leap_day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_709_164_800);
    assert_eq!(
        "20240229-00:00:00.000 +0000",
        super::gc_worker::format_system_time(leap_day)
    );
}

#[derive(Clone)]
struct FakeRuntime {
    state: Arc<Mutex<FakeState>>,
}

struct FakeController {
    keyspace_id: u32,
    txn: u64,
    barriers: HashMap<String, (u64, Option<Duration>)>,
}

struct FakeState {
    controller: Option<FakeController>,
    external_manager: Option<Arc<Mutex<Box<dyn astersql_extworkload::Manager>>>>,
    values: HashMap<String, String>,
    oracle_time: SystemTime,
    current_version: u64,
    safe_point: u64,
    txn_result: SafePointAdvance,
    service_min_safe_point: u64,
    stores: Vec<StoreInfo>,
    ranges: Vec<DelRangeTask>,
    done_ranges: Vec<DelRangeTask>,
    keyspaces: Vec<KeyspaceInfo>,
    null_ranges: Vec<KeyRange>,
    placement_ids: Vec<i64>,
    events: Vec<String>,
    failures: Vec<(String, String)>,
    calls: Vec<String>,
    keyspace_requests: Vec<(u32, u32)>,
    session_failures: usize,
    fail_delete_range: bool,
    fail_unsafe_destroy: bool,
    fail_resolve: bool,
    fail_broadcast: bool,
    broadcast_safe_point: Option<u64>,
    raft_v2: bool,
    starter_mode: bool,
    in_test: bool,
    txn_safe_point_sync_wait_time: Duration,
    unified_gc: bool,
    null_keyspace: bool,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            controller: None,
            external_manager: None,
            values: HashMap::new(),
            oracle_time: SystemTime::UNIX_EPOCH + Duration::from_secs(3_600),
            current_version: 100,
            safe_point: 100,
            txn_result: SafePointAdvance {
                old_safe_point: 0,
                new_safe_point: 100,
                blocker_description: String::new(),
            },
            service_min_safe_point: 0,
            stores: vec![store(StoreState::Up, "tikv")],
            ranges: Vec::new(),
            done_ranges: Vec::new(),
            keyspaces: Vec::new(),
            null_ranges: vec![KeyRange::default()],
            placement_ids: Vec::new(),
            events: Vec::new(),
            failures: Vec::new(),
            calls: Vec::new(),
            keyspace_requests: Vec::new(),
            session_failures: 0,
            fail_delete_range: false,
            fail_unsafe_destroy: false,
            fail_resolve: false,
            fail_broadcast: false,
            broadcast_safe_point: None,
            raft_v2: false,
            starter_mode: false,
            in_test: true,
            txn_safe_point_sync_wait_time: super::gc_worker::txnSafePointSyncWaitTime,
            unified_gc: false,
            null_keyspace: false,
        }
    }
}

impl FakeRuntime {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::default())),
        }
    }

    fn update(&self, update: impl FnOnce(&mut FakeState)) {
        update(&mut self.state.lock().unwrap());
    }

    fn snapshot(&self) -> FakeStateSnapshot {
        let state = self.state.lock().unwrap();
        FakeStateSnapshot {
            values: state.values.clone(),
            events: state.events.clone(),
            failures: state.failures.clone(),
            calls: state.calls.clone(),
            keyspace_requests: state.keyspace_requests.clone(),
        }
    }
}

struct FakeStateSnapshot {
    values: HashMap<String, String>,
    events: Vec<String>,
    failures: Vec<(String, String)>,
    calls: Vec<String>,
    keyspace_requests: Vec<(u32, u32)>,
}

struct FakeSession {
    runtime: FakeRuntime,
}

impl GCSession for FakeSession {
    fn Begin(&mut self) -> GCResult {
        self.runtime
            .update(|state| state.calls.push("begin".into()));
        Ok(())
    }

    fn CommitTxn(&mut self) -> GCResult {
        self.runtime
            .update(|state| state.calls.push("commit".into()));
        Ok(())
    }

    fn RollbackTxn(&mut self) {
        self.runtime
            .update(|state| state.calls.push("rollback".into()));
    }

    fn LoadValue(&mut self, key: &str) -> GCResult<Option<String>> {
        Ok(self.runtime.state.lock().unwrap().values.get(key).cloned())
    }

    fn SaveValue(&mut self, key: &str, value: &str, _comment: &str) -> GCResult {
        self.runtime
            .update(|state| drop(state.values.insert(key.into(), value.into())));
        Ok(())
    }

    fn Close(&mut self) {
        self.runtime
            .update(|state| state.calls.push("close".into()));
    }
}

impl GCWorkerRuntime for FakeRuntime {
    fn ExternalWorkloadManager(
        &self,
    ) -> Option<Arc<Mutex<Box<dyn astersql_extworkload::Manager>>>> {
        self.state.lock().unwrap().external_manager.clone()
    }
    fn CurrentVersion(&self) -> GCResult<u64> {
        Ok(self.state.lock().unwrap().current_version)
    }
    fn IsTiKVStorage(&self) -> bool {
        true
    }
    fn HostName(&self) -> Option<String> {
        Some("test-host".into())
    }
    fn ProcessID(&self) -> u32 {
        42
    }
    fn KeyspaceID(&self) -> u32 {
        self.state
            .lock()
            .unwrap()
            .controller
            .as_ref()
            .map_or(0, |c| c.keyspace_id)
    }
    fn IsUnifiedGC(&self) -> bool {
        self.state.lock().unwrap().unified_gc
    }
    fn IsNullKeyspace(&self) -> bool {
        self.state.lock().unwrap().null_keyspace
    }
    fn KeyspaceName(&self) -> Option<String> {
        Some("test".into())
    }
    fn IsStarterMode(&self) -> bool {
        self.state.lock().unwrap().starter_mode
    }
    fn InTest(&self) -> bool {
        self.state.lock().unwrap().in_test
    }
    fn TxnSafePointSyncWaitTime(&self) -> Duration {
        self.state.lock().unwrap().txn_safe_point_sync_wait_time
    }
    fn CreateSession(&self) -> GCResult<Box<dyn GCSession>> {
        let mut state = self.state.lock().unwrap();
        if state.session_failures > 0 {
            state.session_failures -= 1;
            return Err(GCError::new("session unavailable"));
        }
        Ok(Box::new(FakeSession {
            runtime: self.clone(),
        }))
    }
    fn RegisterStatistics(&self) {
        self.update(|state| state.calls.push("register_statistics".into()));
    }
    fn OracleTime(&self) -> GCResult<SystemTime> {
        Ok(self.state.lock().unwrap().oracle_time)
    }
    fn TimestampFromTime(&self, time: SystemTime) -> u64 {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }
    fn TimeFromTimestamp(&self, timestamp: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(timestamp)
    }
    fn GetGCSafePoint(&self) -> GCResult<u64> {
        Ok(self.state.lock().unwrap().safe_point)
    }
    fn AdvanceTxnSafePoint(&self, target: u64) -> GCResult<SafePointAdvance> {
        let mut state = self.state.lock().unwrap();
        let Some(controller) = state.controller.as_mut() else {
            return Ok(state.txn_result.clone());
        };
        let old = controller.txn;
        let limit = controller
            .barriers
            .values()
            .map(|(ts, _)| *ts)
            .min()
            .unwrap_or(target);
        controller.txn = old.max(target.min(limit));
        let new = controller.txn;
        state.calls.push(format!("advance_txn:{target}"));
        Ok(SafePointAdvance {
            old_safe_point: old,
            new_safe_point: new,
            blocker_description: String::new(),
        })
    }
    fn UpdateServiceGCSafePoint(&self, _id: &str, safe_point: u64) -> GCResult<u64> {
        let state = self.state.lock().unwrap();
        assert!(
            state.controller.is_none() || state.null_keyspace,
            "global service safepoint write"
        );
        Ok(state.service_min_safe_point.min(safe_point))
    }
    fn AdvanceGCSafePoint(&self, safe_point: u64) -> GCResult<SafePointAdvance> {
        self.update(|state| state.calls.push(format!("advance_gc:{safe_point}")));
        let mut state = self.state.lock().unwrap();
        if let Some(controller) = &state.controller {
            assert_eq!(safe_point, controller.txn);
            let old = state.safe_point;
            state.safe_point = old.max(safe_point);
            return Ok(SafePointAdvance {
                old_safe_point: old,
                new_safe_point: state.safe_point,
                blocker_description: String::new(),
            });
        }
        if state.fail_broadcast {
            return Err(GCError::new("broadcast failed"));
        }
        Ok(SafePointAdvance {
            old_safe_point: 0,
            new_safe_point: state.broadcast_safe_point.unwrap_or(safe_point),
            blocker_description: String::new(),
        })
    }
    fn GetAllStores(&self) -> GCResult<Vec<StoreInfo>> {
        Ok(self.state.lock().unwrap().stores.clone())
    }
    fn IsRaftKV2(&self) -> GCResult<bool> {
        Ok(self.state.lock().unwrap().raft_v2)
    }
    fn LoadDeleteRanges(&self, _safe_point: u64) -> GCResult<Vec<DelRangeTask>> {
        Ok(self.state.lock().unwrap().ranges.clone())
    }
    fn LoadDoneDeleteRanges(&self, _before: u64) -> GCResult<Vec<DelRangeTask>> {
        Ok(self.state.lock().unwrap().done_ranges.clone())
    }
    fn DeleteRangeRaftV2(
        &self,
        _range: &KeyRange,
        _concurrency: usize,
        _cancel: &super::gc_worker::CancellationToken,
    ) -> GCResult {
        self.update(|state| state.calls.push("delete_range_raft_v2".into()));
        if self.state.lock().unwrap().fail_delete_range {
            Err(GCError::new("delete range failed"))
        } else {
            Ok(())
        }
    }
    fn UnsafeDestroyRange(
        &self,
        store: &StoreInfo,
        _range: &KeyRange,
        _timeout: Duration,
        _cancel: &super::gc_worker::CancellationToken,
    ) -> GCResult {
        self.update(|state| state.calls.push(format!("unsafe:{}", store.id)));
        if self.state.lock().unwrap().fail_unsafe_destroy {
            Err(GCError::new("unsafe destroy failed"))
        } else {
            Ok(())
        }
    }
    fn GCPlacementRules(&self, _task: &DelRangeTask) -> GCResult<Vec<i64>> {
        if self.state.lock().unwrap().fail_delete_range {
            return Err(GCError::new("placement failed"));
        }
        Ok(self.state.lock().unwrap().placement_ids.clone())
    }
    fn GCLabelRules(&self, _task: &DelRangeTask) -> GCResult {
        if self.state.lock().unwrap().fail_delete_range {
            Err(GCError::new("label failed"))
        } else {
            self.update(|state| state.calls.push("label_rules".into()));
            Ok(())
        }
    }
    fn CompleteDeleteRange(&self, _task: &DelRangeTask, remove_data: bool) -> GCResult {
        self.update(|state| state.calls.push(format!("complete:{remove_data}")));
        Ok(())
    }
    fn DeleteDoneRecord(&self, _task: &DelRangeTask) -> GCResult {
        self.update(|state| state.calls.push("delete_done".into()));
        Ok(())
    }
    fn ResolveLocksForRange(
        &self,
        max_version: u64,
        range: &KeyRange,
        _concurrency: usize,
        _cancel: &super::gc_worker::CancellationToken,
    ) -> GCResult {
        self.update(|state| {
            state.calls.push(format!("resolve:{max_version}"));
            if range != &KeyRange::default() {
                state.calls.push(format!("range:{:?}", range.start_key));
            }
        });
        if self.state.lock().unwrap().fail_resolve {
            Err(GCError::new("resolve failed"))
        } else {
            Ok(())
        }
    }
    fn NullKeyspaceRanges(&self) -> Vec<KeyRange> {
        self.state.lock().unwrap().null_ranges.clone()
    }
    fn GetAllKeyspaces(&self, start_id: u32, limit: u32) -> GCResult<Vec<KeyspaceInfo>> {
        self.update(|state| state.keyspace_requests.push((start_id, limit)));
        Ok(self
            .state
            .lock()
            .unwrap()
            .keyspaces
            .iter()
            .filter(|keyspace| keyspace.id >= start_id)
            .take(limit as usize)
            .cloned()
            .collect())
    }
    fn EncodeKeyspaceRange(&self, keyspace: &KeyspaceInfo) -> GCResult<KeyRange> {
        Ok(KeyRange {
            start_key: keyspace.id.to_be_bytes().to_vec(),
            end_key: keyspace.id.saturating_add(1).to_be_bytes().to_vec(),
        })
    }
    fn TableRange(&self, table_id: i64) -> KeyRange {
        KeyRange {
            start_key: table_id.to_be_bytes().to_vec(),
            end_key: table_id.saturating_add(1).to_be_bytes().to_vec(),
        }
    }
    fn RecordFailure(&self, stage: &str, error: &GCError) {
        self.update(|state| state.failures.push((stage.into(), error.to_string())));
    }
    fn RecordEvent(&self, event: &str) {
        self.update(|state| state.events.push(event.into()));
    }
}

// Serialize startup snapshots with tests that temporarily change the process config.
static CONFIG_LOCK: Mutex<()> = Mutex::new(());

fn worker_fixture() -> (GCWorker, FakeRuntime) {
    let _guard = CONFIG_LOCK.lock().unwrap();
    let runtime = FakeRuntime::new();
    let worker = super::gc_worker::NewGCWorker(Arc::new(runtime.clone())).unwrap();
    (worker, runtime)
}

fn range_task(id: i64) -> DelRangeTask {
    DelRangeTask {
        job_id: id,
        element_id: id,
        range: KeyRange {
            start_key: vec![id as u8],
            end_key: vec![id as u8 + 1],
        },
    }
}

fn keyspace(id: u32, enabled: bool, keyspace_level_gc: bool) -> KeyspaceInfo {
    KeyspaceInfo {
        id,
        name: format!("ks-{id}"),
        enabled,
        keyspace_level_gc,
    }
}

fn assert_resolve_calls(runtime: &FakeRuntime, expected: usize) {
    assert_eq!(
        expected,
        runtime
            .snapshot()
            .calls
            .iter()
            .filter(|call| call.starts_with("resolve:"))
            .count()
    );
}

#[test]
#[allow(non_snake_case)]
fn TestGetOracleTime() {
    let (worker, runtime) = worker_fixture();
    let expected = runtime.state.lock().unwrap().oracle_time;
    assert_eq!(expected, worker.getOracleTime().unwrap());
}

#[test]
#[allow(non_snake_case)]
fn TestPrepareGC() {
    let (worker, runtime) = worker_fixture();
    let result = worker.prepare().unwrap().unwrap();
    assert!(result > 0);
    let snapshot = runtime.snapshot();
    assert!(
        snapshot
            .values
            .contains_key(super::gc_worker::gcLastRunTimeKey)
    );
    assert!(
        snapshot
            .values
            .contains_key(super::gc_worker::gcSafePointKey)
    );
}

#[test]
#[allow(non_snake_case)]
fn TestStatusVars() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state
            .values
            .insert("tikv_gc_leader_uuid".into(), "u".into());
        state.values.insert("tikv_gc_safe_point".into(), "9".into());
    });
    let stats = worker.Stats();
    assert_eq!(Some(&"u".to_string()), stats.get("tidb_gc_leader_uuid"));
    assert_eq!(Some(&"9".to_string()), stats.get("tidb_gc_safe_point"));
}

#[test]
#[allow(non_snake_case)]
fn TestDoGCForOneRegion() {
    let runtime = FakeRuntime::new();
    runtime.update(|state| state.safe_point = 77);
    assert_eq!(77, super::gc_worker::getGCSafePoint(&runtime).unwrap());
}

#[test]
#[allow(non_snake_case)]
fn TestGetGCConcurrency() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.stores.push(store(StoreState::Up, "tikv"));
        state
            .values
            .insert("tikv_gc_auto_concurrency".into(), "true".into());
    });
    assert_eq!(2, worker.getGCConcurrency().unwrap().v);
    runtime.update(|state| {
        state
            .values
            .insert("tikv_gc_auto_concurrency".into(), "false".into());
        state
            .values
            .insert("tikv_gc_concurrency".into(), "7".into());
    });
    assert_eq!(7, worker.getGCConcurrency().unwrap().v);
}

#[test]
#[allow(non_snake_case)]
fn TestCheckGCMode() {
    let (worker, runtime) = worker_fixture();
    assert!(worker.checkUseDistributedGC());
    assert_eq!(
        Some(&"distributed".to_string()),
        runtime.snapshot().values.get("tikv_gc_mode")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestNeedsGCOperationForStore() {
    assert!(needsGCOperationForStore(&store(StoreState::Offline, "tikv")).unwrap());
    assert!(!needsGCOperationForStore(&store(StoreState::Tombstone, "tikv")).unwrap());
}

#[test]
#[allow(non_snake_case)]
fn TestDeleteRangesFailure() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.ranges = vec![range_task(1)];
        state.fail_unsafe_destroy = true;
    });
    worker
        .deleteRanges(
            100,
            gcConcurrency {
                v: 1,
                isAuto: false,
            },
        )
        .unwrap();
    assert!(
        runtime
            .snapshot()
            .failures
            .iter()
            .any(|(stage, _)| stage == "delete_range_item")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestConcurrentDeleteRanges() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| state.ranges = (0..8).map(range_task).collect());
    worker
        .deleteRanges(
            100,
            gcConcurrency {
                v: 8,
                isAuto: false,
            },
        )
        .unwrap();
    assert_eq!(
        8,
        runtime
            .snapshot()
            .calls
            .iter()
            .filter(|call| call.starts_with("unsafe:"))
            .count()
    );
}

#[test]
#[allow(non_snake_case)]
fn TestUnsafeDestroyRangeForRaftkv2() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.raft_v2 = true;
        state.ranges = vec![range_task(1)];
    });
    worker
        .deleteRanges(
            100,
            gcConcurrency {
                v: 1,
                isAuto: false,
            },
        )
        .unwrap();
    let calls = runtime.snapshot().calls;
    assert!(calls.iter().any(|call| call == "delete_range_raft_v2"));
    assert!(!calls.iter().any(|call| call.starts_with("unsafe:")));
}

#[test]
#[allow(non_snake_case)]
fn TestLeaderTick() {
    let (worker, runtime) = worker_fixture();
    assert!(worker.checkLeader().unwrap());
    assert_eq!(
        Some(&worker.uuid),
        runtime.snapshot().values.get("tikv_gc_leader_uuid")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestUnifiedGCNeedsToWait() {
    let (worker, _) = worker_fixture();
    assert!(worker.needsToWait());
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLockRangeInfine() {
    let (worker, runtime) = worker_fixture();
    worker.resolveLocks(10, 2).unwrap();
    assert!(
        runtime
            .snapshot()
            .calls
            .iter()
            .any(|call| call == "resolve:9")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLockRangeMeetRegionCacheMiss() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces.clear();
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 1);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLockRangeMeetRegionEnlargeCausedByRegionMerge() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = vec![keyspace(1, true, false)];
        state.null_ranges = vec![
            KeyRange {
                start_key: vec![1],
                end_key: vec![2],
            },
            KeyRange {
                start_key: vec![2],
                end_key: vec![3],
            },
        ];
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 3);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_NullKeyspaceOnly() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| state.null_keyspace = true);
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 1);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_NullKeyspaceOnlyMultiRegion() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = vec![keyspace(1, false, false)];
        state.null_ranges = vec![
            KeyRange::default(),
            KeyRange {
                start_key: vec![1],
                end_key: vec![2],
            },
        ];
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 2);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_NullKeyspaceInMultiKeyspaceEnvironment() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = vec![keyspace(1, false, false)];
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 1);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_NonNullKeyspaceInMultiKeyspaceEnvironment() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = false;
        state.keyspaces = vec![keyspace(1, true, false)];
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 1);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_UnifiedGCInMixedUsage() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = vec![keyspace(1, true, false), keyspace(2, true, true)];
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 2);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_UnifiedGCWithMaxKeyspaceID() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = vec![keyspace(u32::MAX, true, false)];
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 2);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_UnifiedGCInMultiBatchesOfKeyspaces_8() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = (1..=8).map(|id| keyspace(id, true, false)).collect();
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_resolve_calls(&runtime, 9);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_UnifiedGCInMultiBatchesOfKeyspaces_Last8_Step2() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = (1..=58).map(|id| keyspace(id, true, false)).collect();
    });
    worker.resolveLocks(10, 2).unwrap();
    let snapshot = runtime.snapshot();
    assert_resolve_calls(&runtime, 59);
    assert_eq!(3, snapshot.keyspace_requests.len());
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_UnifiedGCInMultiBatchesOfKeyspaces_MultipleOfBatchSize() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = (1..=50).map(|id| keyspace(id, true, false)).collect();
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_eq!(2, runtime.snapshot().keyspace_requests.len());
    assert_resolve_calls(&runtime, 51);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksWithKeyspaces_UnifiedGCInMultiBatchesOfKeyspaces_MultipleOfBatchSizeToEnd() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.null_keyspace = true;
        state.keyspaces = (1..=51).map(|id| keyspace(id, true, false)).collect();
    });
    worker.resolveLocks(10, 2).unwrap();
    assert_eq!(3, runtime.snapshot().keyspace_requests.len());
    assert_resolve_calls(&runtime, 52);
}

#[test]
#[allow(non_snake_case)]
fn TestResolveLocksNearTxnSafePoint() {
    let (worker, runtime) = worker_fixture();
    worker.resolveLocks(0, 1).unwrap();
    assert!(
        runtime
            .snapshot()
            .calls
            .iter()
            .any(|call| call == "resolve:18446744073709551615")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestRunGCJob() {
    let (worker, runtime) = worker_fixture();
    // Match the Go regression test, which sets txnSafePointSyncWaitTime to zero.
    runtime.update(|state| state.txn_safe_point_sync_wait_time = Duration::ZERO);
    worker
        .runGCJob(
            100,
            gcConcurrency {
                v: 1,
                isAuto: false,
            },
        )
        .unwrap();
    let snapshot = runtime.snapshot();
    assert!(snapshot.events.iter().any(|event| event == "run_job"));
    assert!(snapshot.calls.iter().any(|call| call == "advance_gc:100"));
}

#[test]
#[allow(non_snake_case)]
fn TestSetServiceSafePoint() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| state.service_min_safe_point = 40);
    assert_eq!(40, worker.setGCWorkerServiceSafePoint(100).unwrap());
}

#[test]
#[allow(non_snake_case)]
fn TestRunGCJobAPI() {
    let runtime = FakeRuntime::new();
    // Match the Go regression test, which sets txnSafePointSyncWaitTime to zero.
    runtime.update(|state| state.txn_safe_point_sync_wait_time = Duration::ZERO);
    let state = runtime.state.clone();
    super::gc_worker::RunGCJob(Arc::new(runtime), 100, "api", 1).unwrap();
    assert!(
        state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|call| call == "advance_gc:100")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestRunDistGCJobAPI() {
    let runtime = FakeRuntime::new();
    // Match the Go regression test, which sets txnSafePointSyncWaitTime to zero.
    runtime.update(|state| state.txn_safe_point_sync_wait_time = Duration::ZERO);
    let state = runtime.state.clone();
    super::gc_worker::RunDistributedGCJob(Arc::new(runtime), 100, "distributed", 1).unwrap();
    assert!(
        state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|call| call == "advance_gc:100")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestStartWithRunGCJobFailures() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state
            .values
            .insert("tikv_gc_leader_uuid".into(), "other".into());
        state
            .values
            .insert("tikv_gc_leader_lease".into(), "999999999999999".into());
    });
    worker.Start();
    worker.Close();
    assert_eq!(vec!["not_leader".to_string()], runtime.snapshot().events);
}

#[test]
#[allow(non_snake_case)]
fn TestGCPlacementRules() {
    let runtime = FakeRuntime::new();
    let table_range = runtime.TableRange(1);
    let mut rules = HashMap::new();
    rules.insert(
        "rule".into(),
        super::gc_worker::LabelRule {
            id: "rule".into(),
            ranges: vec![table_range],
        },
    );
    assert_eq!(
        vec!["rule".to_string()],
        super::gc_worker::getGCRules(&[1], &rules, &runtime)
    );
}

#[test]
#[allow(non_snake_case)]
fn TestGCLabelRules() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.ranges = vec![range_task(1)];
        state.placement_ids = vec![1];
    });
    worker
        .deleteRanges(
            100,
            gcConcurrency {
                v: 1,
                isAuto: false,
            },
        )
        .unwrap();
    assert!(
        runtime
            .snapshot()
            .calls
            .iter()
            .any(|call| call == "label_rules")
    );
}

#[test]
#[allow(non_snake_case)]
fn TestGCWithPendingTxn() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.txn_result.old_safe_point = 100;
        state.txn_result.new_safe_point = 100;
    });
    assert!(worker.prepare().unwrap().is_none());
}

#[test]
#[allow(non_snake_case)]
fn TestGCWithPendingTxn2() {
    let (worker, runtime) = worker_fixture();
    runtime.update(|state| {
        state.txn_result.old_safe_point = 50;
        state.txn_result.new_safe_point = 100;
    });
    assert!(worker.prepare().unwrap().is_some());
}

#[test]
#[allow(non_snake_case)]
fn TestSkipGCAndOnlyResolveLock() {
    let runtime = FakeRuntime::new();
    let state = runtime.state.clone();
    super::gc_worker::RunResolveLocks(Arc::new(runtime), 10, "resolve-only", 1).unwrap();
    let calls = state.lock().unwrap().calls.clone();
    assert!(calls.iter().any(|call| call == "resolve:9"));
    assert!(!calls.iter().any(|call| call.starts_with("advance_gc:")));
}

#[test]
#[allow(non_snake_case)]
fn TestCalcDeleteRangeConcurrency() {
    let (worker, _) = worker_fixture();
    assert_eq!(
        1,
        worker.calcDeleteRangeConcurrency(gcConcurrency { v: 2, isAuto: true }, 0)
    );
    assert_eq!(
        2,
        worker.calcDeleteRangeConcurrency(gcConcurrency { v: 8, isAuto: true }, 200_000)
    );
}

struct Gcv2Manager {
    role: String,
    meta: astersql_extworkload::keyspacepb::KeyspaceMeta,
    calls: Arc<Mutex<Vec<(String, u64, u64)>>>,
    fail: bool,
    fail_register: bool,
}
impl astersql_extworkload::Manager for Gcv2Manager {
    fn Close(&mut self) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
    fn Role(&self) -> String {
        self.role.clone()
    }
    fn Meta(&self) -> Option<&astersql_extworkload::keyspacepb::KeyspaceMeta> {
        Some(&self.meta)
    }
    fn InitializeGCV2(
        &mut self,
        _: &astersql_extworkload::context::Context,
        life: std::time::Duration,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        let _ = life;
        Ok(())
    }
    fn AbortGCV2(
        &mut self,
        _: &astersql_extworkload::context::Context,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
    fn RegisterGCV2(
        &mut self,
        _: &astersql_extworkload::context::Context,
        safe_point: u64,
        life: Duration,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        self.calls
            .lock()
            .unwrap()
            .push(("register".into(), safe_point, life.as_secs()));
        if self.fail_register {
            Err(std::io::Error::other("register failed").into())
        } else {
            Ok(())
        }
    }
    fn RecycleGCV2(
        &mut self,
        _: &astersql_extworkload::context::Context,
        safe_point: u64,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        self.calls
            .lock()
            .unwrap()
            .push(("recycle".into(), safe_point, 0));
        if self.fail {
            Err(std::io::Error::other("recycle failed").into())
        } else {
            Ok(())
        }
    }
    fn UpdateGCLifeTime(
        &mut self,
        _: &astersql_extworkload::context::Context,
        life: std::time::Duration,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        let _ = life;
        Ok(())
    }
    fn RegisterTTLTask(
        &mut self,
        _: &astersql_extworkload::context::Context,
        _: i64,
        _: bool,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
    fn DeleteTTLTableInfo(
        &mut self,
        _: &astersql_extworkload::context::Context,
        _: i64,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
    fn RecycleTTLTask(
        &mut self,
        _: &astersql_extworkload::context::Context,
        _: u64,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
    fn UpdateTTLJobEnable(
        &mut self,
        _: &astersql_extworkload::context::Context,
        enabled: bool,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        let _ = enabled;
        Ok(())
    }
    fn RegisterAutoAnalyze(
        &mut self,
        _: &astersql_extworkload::context::Context,
        _: u64,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
    fn RecycleAutoAnalyze(
        &mut self,
        _: &astersql_extworkload::context::Context,
        _: u64,
    ) -> Result<(), astersql_extworkload::ManagerError> {
        Ok(())
    }
}

#[test]
fn gc_job_notifies_controller_after_success() {
    let (worker, runtime) = worker_fixture();
    // Match the Go GC job tests, which set txnSafePointSyncWaitTime to zero.
    runtime.update(|state| state.txn_safe_point_sync_wait_time = Duration::ZERO);
    let calls = Arc::new(Mutex::new(Vec::new()));
    runtime.update(|state| {
        state.external_manager = Some(Arc::new(Mutex::new(Box::new(Gcv2Manager {
            role: "gcv2".into(),
            meta: astersql_extworkload::keyspacepb::KeyspaceMeta {
                config: [("gc_management_type".into(), "keyspace_level".into())].into(),
                ..Default::default()
            },
            calls: calls.clone(),
            fail: false,
            fail_register: false,
        }))));
    });
    worker
        .runGCJob(
            123,
            gcConcurrency {
                v: 1,
                isAuto: false,
            },
        )
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), vec![("recycle".into(), 123, 0)]);
}

#[test]
fn gc_controller_roles_order_and_best_effort_errors() {
    for (role, keyspace_level, recycle_error, register_error, lifetime, expected) in [
        ("master", true, false, false, "24h", 2),
        ("ttl", true, false, false, "24h", 2),
        ("gcv2", true, false, false, "invalid", 1),
        ("auto-analyze", true, false, false, "24h", 0),
        ("gcv2", false, false, false, "24h", 0),
        ("gcv2", true, true, false, "24h", 1),
        ("master", true, true, false, "24h", 2),
        ("master", true, false, true, "24h", 2),
        ("master", true, false, false, "invalid", 1),
    ] {
        let (worker, runtime) = worker_fixture();
        let calls = Arc::new(Mutex::new(Vec::new()));
        runtime.update(|state| {
            state
                .values
                .insert(crate::gc_worker::gcLifeTimeKey.into(), lifetime.into());
            state.external_manager = Some(Arc::new(Mutex::new(Box::new(Gcv2Manager {
                role: role.into(),
                meta: astersql_extworkload::keyspacepb::KeyspaceMeta {
                    config: [(
                        "gc_management_type".into(),
                        if keyspace_level {
                            "keyspace_level"
                        } else {
                            "unified"
                        }
                        .into(),
                    )]
                    .into(),
                    ..Default::default()
                },
                calls: calls.clone(),
                fail: recycle_error,
                fail_register: register_error,
            }))));
        });
        worker.notifyGCV2AfterGC(123);
        let calls = calls.lock().unwrap();
        assert_eq!(expected, calls.len(), "{role}/{keyspace_level}/{lifetime}");
        if expected > 0 {
            assert_eq!(calls[0], ("recycle".into(), 123, 0));
        }
        if expected > 1 {
            assert_eq!(calls[1], ("register".into(), 123, 86400));
        }
        if recycle_error || register_error || (role == "master" && lifetime == "invalid") {
            assert!(
                runtime
                    .snapshot()
                    .events
                    .iter()
                    .any(|event| event.starts_with("failed_") && event.contains("gcv2"))
            );
            assert!(runtime.snapshot().failures.is_empty());
        }
    }
}

#[test]
fn gc_job_notifies_actual_safe_point_and_skips_failed_broadcast() {
    for fail_broadcast in [false, true] {
        let (worker, runtime) = worker_fixture();
        let calls = Arc::new(Mutex::new(Vec::new()));
        runtime.update(|state| {
            state.broadcast_safe_point = Some(150);
            state.fail_broadcast = fail_broadcast;
            state.external_manager = Some(Arc::new(Mutex::new(Box::new(Gcv2Manager {
                role: "gcv2".into(),
                meta: astersql_extworkload::keyspacepb::KeyspaceMeta {
                    config: [("gc_management_type".into(), "keyspace_level".into())].into(),
                    ..Default::default()
                },
                calls: calls.clone(),
                fail: false,
                fail_register: false,
            }))));
        });
        let result = worker.runGCJob(
            100,
            gcConcurrency {
                v: 1,
                isAuto: false,
            },
        );
        assert_eq!(fail_broadcast, result.is_err());
        assert_eq!(
            *calls.lock().unwrap(),
            if fail_broadcast {
                vec![]
            } else {
                vec![("recycle".into(), 150, 0)]
            }
        );
    }
}

#[test]
#[allow(non_snake_case)]
fn TestGCPlacementRulesForMaterializedViewOutOfPlaceCutover() {
    use astersql_ddl_placement as placement;
    use astersql_domain_infosync::{PlacementManager, mockPlacementManager};
    use astersql_meta_model::group_3::{
        ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER, Job, JobVersion,
    };
    let manager = mockPlacementManager::default();
    let mut old = placement::NewBundleFromOptions(Some(&placement::model::PlacementSettings {
        PrimaryRegion: "r1".into(),
        Regions: "r1, r2".into(),
        ..Default::default()
    }))
    .unwrap()
    .unwrap();
    old.ID = placement::GroupID(40);
    let mut shadow = old.clone();
    shadow.ID = placement::GroupID(41);
    manager.PutRuleBundles(&[old, shadow.clone()]).unwrap();
    assert!(
        !manager
            .GetRuleBundle(&placement::GroupID(40))
            .unwrap()
            .IsEmpty()
    );
    let mut job = Job {
        id: 1,
        table_id: 40,
        tp: ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER,
        version: JobVersion::V2,
        raw_args: br#"{"old_mview_id":40,"shadow_table_id":41,"build_read_tso":1}"#.to_vec(),
        ..Default::default()
    };
    let mut cache = std::collections::HashSet::new();
    super::gc_worker::gc_mview_cutover_placement(&mut job, &manager, &mut cache).unwrap();
    assert_eq!(cache, std::collections::HashSet::from([40]));
    assert!(
        manager
            .GetRuleBundle(&placement::GroupID(40))
            .unwrap()
            .IsEmpty()
    );
    let retained = manager.GetRuleBundle(&placement::GroupID(41)).unwrap();
    assert!(!retained.IsEmpty());
    assert_eq!(retained.String(), shadow.String());
    for cancelled in [false, true] {
        let mut cache = std::collections::HashSet::new();
        let bundles: Vec<_> = (40..=43)
            .map(|id| {
                let mut bundle = shadow.clone();
                bundle.ID = placement::GroupID(id);
                bundle
            })
            .collect();
        manager.PutRuleBundles(&bundles).unwrap();
        job.raw_args = br#"{"old_mview_id":40,"shadow_table_id":41,"old_mlog_id":42,"new_mlog_id":43,"build_read_tso":1}"#.to_vec();
        job.clear_decoded_args();
        job.state = if cancelled {
            astersql_meta_model::group_3::JobState::Cancelled
        } else {
            astersql_meta_model::group_3::JobState::Synced
        };
        super::gc_worker::gc_mview_cutover_placement(&mut job, &manager, &mut cache).unwrap();
        for id in 40..=43 {
            let retired = if cancelled {
                id == 43
            } else {
                id == 40 || id == 42
            };
            assert_eq!(cache.contains(&id), retired);
            assert_eq!(
                manager
                    .GetRuleBundle(&placement::GroupID(id))
                    .unwrap()
                    .IsEmpty(),
                retired
            );
        }
    }
}

mod freeze {
    use super::{CONFIG_LOCK, FakeController, FakeRuntime};
    use crate::gc_worker::{
        GCWorker, GCWorkerRuntime, NewGCWorker, booleanFalse, booleanTrue, format_system_time,
        gcDefaultLifeTime, gcEnableKey, gcLastRunTimeKey, gcLeaderLeaseKey, gcLeaderUUIDKey,
        gcSafePointKey, gcWorkerLease, parse_system_time,
    };
    use astersql_config::{Config, get_global_config, store_global_config, update_global};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, SystemTime};

    struct RestoreConfig(Arc<Config>);

    impl Drop for RestoreConfig {
        fn drop(&mut self) {
            store_global_config(self.0.as_ref().clone());
        }
    }

    fn new_worker(runtime: &FakeRuntime) -> GCWorker {
        NewGCWorker(Arc::new(runtime.clone())).unwrap()
    }

    #[test]
    #[allow(non_snake_case)]
    fn TestCheckGCEnableWithDisableGC() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        let _restore = RestoreConfig(get_global_config());
        let runtime = FakeRuntime::new();
        for (disabled, sql, expected) in [
            (true, booleanTrue, false),
            (true, booleanFalse, false),
            (false, booleanTrue, true),
            (false, booleanFalse, false),
        ] {
            update_global(|config| config.disable_gc = disabled);
            let worker = new_worker(&runtime);
            update_global(|config| config.disable_gc = !disabled);
            runtime.update(|state| {
                state.values.insert(gcEnableKey.into(), sql.into());
            });
            assert_eq!(worker.checkGCEnable().unwrap(), expected);
            if !expected {
                assert_eq!(worker.prepare().unwrap(), None);
                let reason = if disabled {
                    "disable-gc"
                } else {
                    "tidb_gc_enable"
                };
                assert_eq!(
                    runtime.snapshot().events.last().unwrap(),
                    &format!("gc status is disabled. reason={reason}")
                );
            }
            assert_eq!(runtime.snapshot().values[gcEnableKey], sql);
        }
    }

    #[test]
    #[allow(non_snake_case)]
    fn TestDisableGCDoesNotInitializeEnable() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        let _restore = RestoreConfig(get_global_config());
        let runtime = FakeRuntime::new();
        update_global(|config| config.disable_gc = true);
        let worker = new_worker(&runtime);
        let calls = runtime.snapshot().calls;
        assert!(!worker.checkGCEnable().unwrap());
        assert_eq!(runtime.snapshot().calls, calls);
        assert!(!runtime.snapshot().values.contains_key(gcEnableKey));

        update_global(|config| config.disable_gc = false);
        assert!(new_worker(&runtime).checkGCEnable().unwrap());
        assert_eq!(runtime.snapshot().values[gcEnableKey], booleanTrue);
    }

    #[test]
    #[allow(non_snake_case)]
    fn TestDisableGCAcrossWorkerRestart() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        let _restore = RestoreConfig(get_global_config());
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("tidb.toml");
        for keyspace_id in [u32::MAX, 42] {
            let runtime = FakeRuntime::new();
            let now = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
            let old_last_run = now - Duration::from_secs(3600);
            let old_time = now - Duration::from_secs(7200);
            let old = runtime.TimestampFromTime(old_time);
            let barrier = runtime.TimestampFromTime(now - Duration::from_secs(300));
            let target = runtime.TimestampFromTime(now - gcDefaultLifeTime);
            runtime.update(|state| {
                state.oracle_time = now;
                state.null_keyspace = keyspace_id == u32::MAX;
                // Starter's first tick is eligible immediately, without sleeping for gcWaitTime.
                state.starter_mode = true;
                state.in_test = false;
                state.txn_safe_point_sync_wait_time = Duration::ZERO;
                state.safe_point = old;
                state.controller = Some(FakeController {
                    keyspace_id,
                    txn: old,
                    barriers: [("backup".into(), (barrier, None))].into(),
                });
                state.values.insert(gcEnableKey.into(), booleanTrue.into());
                state
                    .values
                    .insert(gcLastRunTimeKey.into(), format_system_time(old_last_run));
                state
                    .values
                    .insert(gcSafePointKey.into(), format_system_time(old_time));
            });

            for frozen in [true, false] {
                std::fs::write(&file, format!("disable-gc = {frozen}")).unwrap();
                update_global(|config| config.load(&file).unwrap());
                runtime.update(|state| {
                    state.current_version += 1;
                    state.values.insert(
                        gcLeaderLeaseKey.into(),
                        format_system_time(SystemTime::now() - gcWorkerLease),
                    );
                });
                let worker = new_worker(&runtime);
                assert_eq!(worker.keyspaceID, keyspace_id);
                let (done, result) = mpsc::channel();
                worker.tick(&done);
                drop(done);
                if frozen {
                    assert!(matches!(
                        result.try_recv(),
                        Err(mpsc::TryRecvError::Disconnected)
                    ));
                } else {
                    result
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap()
                        .unwrap();
                }
                let state = runtime.state.lock().unwrap();
                assert!(state.failures.is_empty(), "{:?}", state.failures);
                assert_eq!(state.values[gcLeaderUUIDKey], worker.uuid);
                assert_eq!(state.values[gcEnableKey], booleanTrue);
                let last = parse_system_time(&state.values[gcLastRunTimeKey]).unwrap();
                assert_eq!(last, if frozen { old_last_run } else { now });
                let sql = parse_system_time(&state.values[gcSafePointKey]).unwrap();
                assert_eq!(state.safe_point, if frozen { old } else { target });
                assert_eq!(runtime.TimestampFromTime(sql), state.safe_point);
                let controller = state.controller.as_ref().unwrap();
                assert_eq!(controller.txn, state.safe_point);
                assert_eq!(controller.barriers.len(), 1);
                assert_eq!(controller.barriers["backup"], (barrier, None));
                assert_eq!(state.events.iter().any(|event| event == "run_job"), !frozen);
                assert_eq!(
                    state
                        .calls
                        .iter()
                        .filter(|call| call.starts_with("advance_"))
                        .count(),
                    if frozen { 0 } else { 2 }
                );
            }
        }
    }
}
