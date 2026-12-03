// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::region_cache_handler::{
    RegionCacheAction, RegionCacheRequestError, RegionCacheStore, serve_region_cache,
};
use astersql_store_driver::{StoreCacheRefresh, StoreCacheStatus};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const BUSY: &str = "store cache refresh is in progress";

#[derive(Default)]
struct FakeCache {
    state: Mutex<FakeState>,
    reset_error: Option<&'static str>,
    on_start: Option<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct FakeState {
    current: StoreCacheStatus,
    startup: FakeRefreshResult,
    calls: Vec<(&'static str, u64)>,
}

#[derive(Default)]
struct FakeRefreshResult {
    status: StoreCacheStatus,
    errors: Vec<&'static str>,
}

impl StoreCacheRefresh for FakeCache {
    fn cache_status(&self, store_id: u64) -> Result<StoreCacheStatus, String> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(("status", store_id));
        Ok(state.current)
    }

    fn start_cache_refresh(&self, store_id: u64) -> Result<StoreCacheStatus, String> {
        if let Some(on_start) = &self.on_start {
            on_start();
        }
        let mut state = self.state.lock().unwrap();
        state.calls.push(("start", store_id));
        let startup = state.startup.status;
        state.current = startup;
        Ok(startup)
    }

    fn reset_cache_refresh(&self, store_id: u64) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(("reset", store_id));
        if let Some(error) = self.reset_error {
            return Err(error.into());
        }
        state.current.failed = 0;
        state.startup.status.failed = 0;
        Ok(())
    }
}

fn status(matched: usize, failed: usize, ready: bool, observed_at: i64) -> StoreCacheStatus {
    StoreCacheStatus {
        matched,
        failed,
        ready,
        observed_at,
        ..StoreCacheStatus::default()
    }
}

fn cache(current: StoreCacheStatus, startup: StoreCacheStatus) -> Arc<FakeCache> {
    Arc::new(FakeCache {
        state: Mutex::new(FakeState {
            current,
            startup: FakeRefreshResult {
                status: startup,
                ..FakeRefreshResult::default()
            },
            ..FakeState::default()
        }),
        ..FakeCache::default()
    })
}

fn request(
    action: RegionCacheAction,
    query: &str,
    stores: &[(&str, u64, &Arc<FakeCache>)],
) -> Value {
    serve_region_cache(action, query, || {
        stores
            .iter()
            .map(|(keyspace, cluster_id, cache)| RegionCacheStore {
                keyspace: (*keyspace).into(),
                cluster_id: *cluster_id,
                refresh: Arc::clone(*cache) as Arc<dyn StoreCacheRefresh>,
            })
            .collect()
    })
    .unwrap()
}

#[test]
fn TestRegionCacheHandlerGetPost() {
    let fake = cache(status(3, 0, false, 1), status(1, 0, false, 2));
    let stores = [("ks1", 99, &fake)];
    assert_eq!(
        request(RegionCacheAction::Status, "store_id=7", &stores),
        json!({"ready": false, "remaining": 3, "failed": 0, "observed_at": 1}),
    );
    assert_eq!(
        request(RegionCacheAction::Status, "store_id=7&detail=1", &stores)["stores"],
        json!([{"keyspace": "ks1", "cluster_id": 99, "observed_at": 1,
                "ready": false, "remaining": 3, "failed": 0}]),
    );
    assert_eq!(
        request(RegionCacheAction::Refresh, "store_id=7", &stores),
        json!({"ready": false, "remaining": 1, "failed": 0, "observed_at": 2}),
    );
    assert_eq!(
        fake.state.lock().unwrap().calls,
        [("status", 7), ("status", 7), ("start", 7)]
    );
}

#[test]
fn TestRegionCacheHandlerRouteMethods() {
    // The status router independently covers method routing with its normal entry point.
    assert!(crate::tikv_handler::parseQuery("store_id=%FF", true).is_err());
    for (query, expected) in [
        ("", RegionCacheRequestError::MissingStoreId),
        (
            "store_id&store_id=7",
            RegionCacheRequestError::MissingStoreId,
        ),
        ("store_id=0", RegionCacheRequestError::InvalidStoreId),
        ("store_id=%2B7", RegionCacheRequestError::InvalidStoreId),
        (
            "store_id=%FF&store_id=7",
            RegionCacheRequestError::InvalidStoreId,
        ),
        (
            "store_id=18446744073709551616",
            RegionCacheRequestError::InvalidStoreId,
        ),
        ("store_id=7", RegionCacheRequestError::UnsupportedStore),
    ] {
        assert_eq!(
            serve_region_cache(RegionCacheAction::Status, query, Vec::new),
            Err(expected),
        );
    }
    let fake = cache(status(0, 0, false, 0), StoreCacheStatus::default());
    let result = request(
        RegionCacheAction::Status,
        "store_id=%GG&store_id=3;detail=true&%73tore_id=7&store_id=9&detail=TRUE",
        &[("", 0, &fake)],
    );
    assert_eq!(result, json!({"ready": true, "remaining": 0, "failed": 0}));
    assert_eq!(fake.state.lock().unwrap().calls, [("status", 7)]);
}

#[test]
fn TestRegionCacheHandlerResetThenRefresh() {
    let fake = cache(status(0, 2, false, 0), status(0, 0, true, 0));
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7&reset=1",
        &[("ks1", 1, &fake)],
    );
    assert_eq!(
        fake.state.lock().unwrap().calls,
        [("reset", 7), ("start", 7)]
    );
    assert_eq!(result, json!({"ready": true, "remaining": 0, "failed": 0}));
}

#[test]
fn TestRegionCacheHandlerResetBusySkipsRefresh() {
    let fake = Arc::new(FakeCache {
        reset_error: Some(BUSY),
        ..FakeCache::default()
    });
    let later = cache(StoreCacheStatus::default(), status(0, 0, true, 0));
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7&reset=true&detail=true",
        &[("ks1", 1, &fake), ("ks2", 1, &later)],
    );
    assert_eq!(fake.state.lock().unwrap().calls, [("reset", 7)]);
    assert_eq!(
        later.state.lock().unwrap().calls,
        [("reset", 7), ("start", 7)]
    );
    assert_eq!(
        result,
        json!({"ready": false, "remaining": 0, "failed": 0, "errors": [BUSY], "stores": [
            {"keyspace": "ks1", "cluster_id": 1, "ready": false, "remaining": 0,
             "failed": 0, "errors": [BUSY]},
            {"keyspace": "ks2", "cluster_id": 1, "ready": true, "remaining": 0, "failed": 0}
        ]}),
    );
    let stores: Vec<_> = (1..=10)
        .map(|cluster_id| ("ks1", cluster_id, &fake))
        .collect();
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7&reset=1&detail=1",
        &stores,
    );
    assert_eq!(result["errors"].as_array().unwrap().len(), 8);
    assert_eq!(result["stores"].as_array().unwrap().len(), 10);
}

#[test]
fn TestRegionCacheHandlerResetRespectsCancel() {
    // The status-router test covers the closed peer. This boundary accepts no
    // request context, and the backend still receives both operations in order.
    let fake = cache(status(0, 2, false, 0), status(0, 0, true, 0));
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7&reset=1",
        &[("ks1", 1, &fake)],
    );
    assert_eq!(
        fake.state.lock().unwrap().calls,
        [("reset", 7), ("start", 7)]
    );
    assert_eq!(result, json!({"ready": true, "remaining": 0, "failed": 0}));
}

#[test]
fn TestRegionCacheHandlerSumsSystemAndBusinessStores() {
    let system = cache(status(2, 0, false, 2), StoreCacheStatus::default());
    let business = cache(status(3, 1, false, 1), StoreCacheStatus::default());
    let stores = [("SYSTEM", 11, &system), ("keyspace1", 11, &business)];
    assert_eq!(
        request(RegionCacheAction::Status, "store_id=7", &stores),
        json!({"ready": false, "remaining": 5, "failed": 1, "observed_at": 1}),
    );
    let result = request(RegionCacheAction::Status, "store_id=7&detail=1", &stores);
    assert_eq!(result["stores"][0]["keyspace"], "SYSTEM");
    assert_eq!(result["stores"][1]["keyspace"], "keyspace1");
    assert_eq!(result["stores"][0]["observed_at"], 2);
    assert_eq!(result["stores"][1]["observed_at"], 1);
}

#[test]
fn TestRegionCacheHandlerPostContinuesAfterOneStoreFails() {
    let failing = cache(StoreCacheStatus::default(), status(2, 2, false, 0));
    let ok = cache(StoreCacheStatus::default(), status(0, 0, true, 0));
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7&detail=1",
        &[("SYSTEM", 11, &failing), ("keyspace1", 11, &ok)],
    );
    assert_eq!(failing.state.lock().unwrap().calls, [("start", 7)]);
    assert_eq!(ok.state.lock().unwrap().calls, [("start", 7)]);
    assert_eq!(
        result,
        json!({"ready": false, "remaining": 2, "failed": 2, "stores": [
            {"keyspace": "SYSTEM", "cluster_id": 11, "ready": false, "remaining": 2, "failed": 2},
            {"keyspace": "keyspace1", "cluster_id": 11, "ready": true, "remaining": 0, "failed": 0}
        ]}),
    );
}

#[test]
fn TestRegionCacheHandlerPostStartsLaterStoresAfterCancel() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let first = Arc::new(FakeCache {
        state: Mutex::new(FakeState {
            startup: FakeRefreshResult {
                status: status(0, 0, true, 0),
                ..FakeRefreshResult::default()
            },
            ..FakeState::default()
        }),
        on_start: Some(Box::new({
            let cancelled = cancelled.clone();
            move || cancelled.store(true, Ordering::Relaxed)
        })),
        ..FakeCache::default()
    });
    let second = Arc::new(FakeCache {
        state: Mutex::new(FakeState {
            startup: FakeRefreshResult {
                status: status(0, 0, true, 0),
                ..FakeRefreshResult::default()
            },
            ..FakeState::default()
        }),
        on_start: Some(Box::new(move || assert!(cancelled.load(Ordering::Relaxed)))),
        ..FakeCache::default()
    });
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7",
        &[("SYSTEM", 11, &first), ("keyspace1", 11, &second)],
    );
    assert_eq!(first.state.lock().unwrap().calls, [("start", 7)]);
    assert_eq!(second.state.lock().unwrap().calls, [("start", 7)]);
    assert_eq!(result, json!({"ready": true, "remaining": 0, "failed": 0}));
}

#[test]
fn TestRegionCacheHandlerPostReportsInProgressAcrossStores() {
    let running = StoreCacheStatus {
        in_progress: true,
        ..StoreCacheStatus::default()
    };
    for running_first in [true, false] {
        let idle = status(0, 0, true, 0);
        let (first, second) = if running_first {
            (running, idle)
        } else {
            (idle, running)
        };
        let first = cache(StoreCacheStatus::default(), first);
        let second = cache(StoreCacheStatus::default(), second);
        let stores = [("SYSTEM", 11, &first), ("keyspace1", 11, &second)];
        for action in [RegionCacheAction::Refresh, RegionCacheAction::Status] {
            let result = request(action, "store_id=7&detail=1", &stores);
            assert_eq!(result["ready"], false);
            assert_eq!(result["in_progress"], true);
            assert_eq!(
                result["stores"][usize::from(!running_first)]["in_progress"],
                true
            );
            assert!(
                result["stores"][usize::from(running_first)]
                    .get("in_progress")
                    .is_none()
            );
        }
        assert_eq!(
            first.state.lock().unwrap().calls,
            [("start", 7), ("status", 7)]
        );
        assert_eq!(
            second.state.lock().unwrap().calls,
            [("start", 7), ("status", 7)]
        );
    }
}

#[test]
fn TestRegionCacheHandlerZeroCountsKeepNotReady() {
    let fake = cache(StoreCacheStatus::default(), status(0, 0, false, 9));
    fake.state
        .lock()
        .unwrap()
        .startup
        .errors
        .push("context canceled");
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7",
        &[("ks1", 1, &fake)],
    );
    assert_eq!(
        result,
        json!({"ready": false, "remaining": 0, "failed": 0, "observed_at": 9})
    );
}

#[test]
fn TestRegionCacheHandlerDiagnosticErrorsDoNotBlockReady() {
    let fake = cache(StoreCacheStatus::default(), status(0, 0, true, 11));
    fake.state
        .lock()
        .unwrap()
        .startup
        .errors
        .push("stale probe timeout");
    let result = request(
        RegionCacheAction::Refresh,
        "store_id=7",
        &[("ks1", 1, &fake)],
    );
    assert_eq!(
        result,
        json!({"ready": true, "remaining": 0, "failed": 0, "observed_at": 11})
    );
}
