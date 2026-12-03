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

use crate::tikv_handler::unescape_query_bytes;
use astersql_store_driver::{ListCachedStores, StoreCacheRefresh};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// Route action selected by the status HTTP router.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RegionCacheAction {
    Status,
    Refresh,
}

/// Request errors that determine the HTTP status before a store is queried.
#[derive(Debug, PartialEq, Eq)]
pub enum RegionCacheRequestError {
    MissingStoreId,
    InvalidStoreId,
    UnsupportedStore,
}

impl RegionCacheRequestError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::MissingStoreId | Self::InvalidStoreId => 400,
            Self::UnsupportedStore => 501,
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::MissingStoreId => "store_id is required",
            Self::InvalidStoreId => "store_id is invalid",
            Self::UnsupportedStore => "store does not support region cache refresh",
        }
    }
}

pub(crate) struct RegionCacheStore {
    pub(crate) keyspace: String,
    pub(crate) cluster_id: u64,
    pub(crate) refresh: Arc<dyn StoreCacheRefresh>,
}

#[derive(Default, Serialize)]
struct CacheState {
    ready: bool,
    remaining: usize,
    failed: usize,
    #[serde(skip_serializing_if = "is_false")]
    in_progress: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    observed_at: i64,
}

#[derive(Serialize)]
struct StoreDetail {
    #[serde(skip_serializing_if = "String::is_empty")]
    keyspace: String,
    #[serde(skip_serializing_if = "is_zero")]
    cluster_id: u64,
    #[serde(flatten)]
    state: CacheState,
}

#[derive(Default, Serialize)]
struct CacheResult {
    #[serde(flatten)]
    state: CacheState,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stores: Vec<StoreDetail>,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Inspect or start refreshes using the live TiKV stores registered in this process.
pub fn region_cache_response(
    action: RegionCacheAction,
    query: &str,
    primary: impl FnOnce() -> Option<(String, u64)>,
) -> Result<Value, RegionCacheRequestError> {
    serve_region_cache(action, query, || {
        // The driver's registry already uses the (cluster, keyspace) identity.
        let mut stores: Vec<_> = ListCachedStores()
            .into_iter()
            .filter_map(|store| {
                let refresh = store.region_cache_refresh()?;
                Some(RegionCacheStore {
                    keyspace: store.GetKeyspace(),
                    cluster_id: store.GetClusterID(),
                    refresh,
                })
            })
            .collect();
        if let Some((keyspace, cluster_id)) = primary()
            && let Some(index) = stores
                .iter()
                .position(|store| store.keyspace == keyspace && store.cluster_id == cluster_id)
        {
            stores.swap(0, index);
        }
        stores
    })
}

pub(crate) fn serve_region_cache(
    action: RegionCacheAction,
    query: &str,
    stores: impl FnOnce() -> Vec<RegionCacheStore>,
) -> Result<Value, RegionCacheRequestError> {
    let query = region_cache_query(query);
    let raw_id = query.get("store_id").map(Vec::as_slice).unwrap_or(b"");
    if raw_id.is_empty() {
        return Err(RegionCacheRequestError::MissingStoreId);
    }
    let store_id = std::str::from_utf8(raw_id)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&id| id > 0 && !raw_id.starts_with(b"+"))
        .ok_or(RegionCacheRequestError::InvalidStoreId)?;

    let stores = stores();
    if stores.is_empty() {
        return Err(RegionCacheRequestError::UnsupportedStore);
    }

    let enabled = |name| matches!(query.get(name).map(Vec::as_slice), Some(b"1" | b"true"));
    let reset = action == RegionCacheAction::Refresh && enabled("reset");
    let detail = enabled("detail");
    let mut result = CacheResult::default();
    result.state.ready = true;
    for store in stores {
        let status = if reset {
            store.refresh.reset_cache_refresh(store_id)
        } else {
            Ok(())
        }
        .and_then(|()| match action {
            RegionCacheAction::Status => store.refresh.cache_status(store_id),
            RegionCacheAction::Refresh => store.refresh.start_cache_refresh(store_id),
        });
        let item = match status {
            Err(error) => CacheState {
                errors: vec![error],
                ..CacheState::default()
            },
            Ok(status) => {
                let ready = match action {
                    RegionCacheAction::Status => {
                        status.matched == 0 && status.failed == 0 && !status.in_progress
                    }
                    RegionCacheAction::Refresh => status.ready,
                };
                CacheState {
                    ready,
                    remaining: status.matched,
                    failed: status.failed,
                    in_progress: status.in_progress,
                    observed_at: status.observed_at,
                    ..CacheState::default()
                }
            }
        };

        let aggregate = &mut result.state;
        aggregate.ready &= item.ready;
        aggregate.remaining += item.remaining;
        aggregate.failed += item.failed;
        aggregate.in_progress |= item.in_progress;
        aggregate.errors.extend(item.errors.iter().cloned());
        if item.observed_at > 0
            && (aggregate.observed_at == 0 || item.observed_at < aggregate.observed_at)
        {
            aggregate.observed_at = item.observed_at;
        }
        if detail {
            result.stores.push(StoreDetail {
                keyspace: store.keyspace,
                cluster_id: store.cluster_id,
                state: item,
            });
        }
    }
    result.state.errors.truncate(8);
    result.state.ready &=
        result.state.remaining == 0 && result.state.failed == 0 && !result.state.in_progress;
    Ok(serde_json::to_value(result)
        .expect("RegionCache response contains only serializable fields"))
}

/// Route queries use Go URL.Query first-value semantics and ignore malformed pairs.
fn region_cache_query(query: &str) -> HashMap<&'static str, Vec<u8>> {
    let mut values = HashMap::new();
    for pair in query.split('&').filter(|pair| !pair.contains(';')) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = match unescape_query_bytes(key).as_deref() {
            Ok(b"store_id") => "store_id",
            Ok(b"reset") => "reset",
            Ok(b"detail") => "detail",
            _ => continue,
        };
        if let Ok(value) = unescape_query_bytes(value) {
            values.entry(key).or_insert(value);
        }
    }
    values
}
