// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use astersql_domain_crossks::Cancellation;
use astersql_session::runtime::{
    crossks_session_pool::CrossKSSessionPool, system_session::SystemSessionPool,
};
use serde::Deserializer;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

pub const PATH: &str = "/keyspaces/jobs/active";
pub const MAX_BYTES: usize = 256 * 1024;
pub(super) const QUERIES: [&str; 2] = [
    "select count(1) from mysql.tidb_ddl_job",
    "select count(1) from mysql.tidb_import_jobs where status in ('pending', 'running')",
];

static RUNNING: AtomicBool = AtomicBool::new(false);
struct Admission;
impl Drop for Admission {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct Input {
    keyspaces: Option<Vec<Option<String>>>,
    concurrency: Option<i64>,
}

// Match encoding/json's case-insensitive field names and skip unknown fields
// without retaining their contents or echoing malformed values to the client.
impl<'de> Visitor<'de> for Input {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a keyspace jobs request")
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_map<M: MapAccess<'de>>(mut self, mut map: M) -> Result<Self, M::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key.eq_ignore_ascii_case("keyspaces") {
                self.keyspaces = map.next_value()?;
            } else if key.eq_ignore_ascii_case("concurrency") {
                if let Some(limit) = map.next_value::<Option<i64>>()? {
                    self.concurrency = Some(limit);
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(self)
    }
}

pub fn count_keyspace(
    domain: &astersql_domain::Domain,
    ctx: &Cancellation,
    name: &str,
) -> Result<[i64; 2], String> {
    if let Some(error) = ctx.error() {
        return Err(error.to_string());
    }
    let cancel = ctx.clone();
    domain
        .storage()
        .with_storage(|store| store.CheckPDKeyspace(name, Arc::new(move || cancel.is_cancelled())))
        .map_err(|e| format!("failed to load keyspace {name} from PD: {e}"))?;
    let holder = format!("http/active-jobs/{}", uuid::Uuid::new_v4());
    let runtime = domain.acquire_ks_runtime_with_context(ctx, name, &holder)?;
    // RuntimeHandle::drop releases with close_if_idle=false, after the session.
    if let Some(e) = ctx.error() {
        return Err(e.to_string());
    }
    let pool: Arc<dyn std::any::Any + Send + Sync> = runtime.system_session_pool();
    if let Some(pool) = pool.downcast_ref::<SystemSessionPool>() {
        return pool.query_internal_counts(ctx, QUERIES);
    }
    let pool = pool
        .downcast::<CrossKSSessionPool>()
        .map_err(|_| "unsupported system session pool")?;
    let lease = pool.acquire()?;
    lease.query_internal_counts(ctx, QUERIES)
}

pub type Response = Result<Value, (u16, String)>;

pub fn serve(
    method: &str,
    body: &[u8],
    peer_closed: Option<&mut dyn FnMut() -> bool>,
    check: impl Fn(&Cancellation, &str) -> Result<[i64; 2], String> + Sync,
) -> Response {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    serve_with_limit(method, body, peer_closed, cpus, check)
}

pub(super) fn serve_with_limit(
    method: &str,
    body: &[u8],
    mut peer_closed: Option<&mut dyn FnMut() -> bool>,
    cpus: usize,
    check: impl Fn(&Cancellation, &str) -> Result<[i64; 2], String> + Sync,
) -> Response {
    if method != "POST" {
        return Err((405, "this API only supports POST".into()));
    }
    if body.len() > MAX_BYTES {
        return Err((400, "http: request body too large".into()));
    }
    let mut decoder = serde_json::Deserializer::from_slice(body);
    let input = (&mut decoder)
        .deserialize_any(Input::default())
        .and_then(|input| decoder.end().map(|_| input))
        .map_err(|_| (400, "invalid JSON request".to_owned()))?;
    let names = input.keyspaces.unwrap_or_default();
    if names.is_empty() {
        return Err((400, "keyspaces must not be empty".into()));
    }
    if names.len() > 1000 {
        return Err((400, "keyspaces must contain at most 1000 entries".into()));
    }
    let mut seen = HashSet::new();
    let mut jobs = Vec::new();
    for (i, name) in names.into_iter().enumerate() {
        let name = name.unwrap_or_default();
        if name.is_empty()
            || name == "SYSTEM"
            || astersql_util_naming::CheckKeyspaceName(&name).is_err()
        {
            return Err((400, format!("invalid user keyspace at index {i}")));
        }
        if seen.insert(name.clone()) {
            jobs.push((name, OnceLock::new()));
        }
    }
    RUNNING
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map_err(|_| (429, "another active-jobs request is in progress".to_owned()))?;
    let admission = Admission;
    let workers = (input.concurrency.unwrap_or(1).max(1) as usize)
        .min(cpus.max(1))
        .min(jobs.len());
    let ctx = Cancellation::with_deadline(Instant::now() + Duration::from_secs(120));
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers {
            handles.push(scope.spawn(|| {
                while let Some((name, result)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let counts = match ctx.error() {
                        Some(e) => Err(e.to_string()),
                        None => check(&ctx, name),
                    };
                    result.set(counts).unwrap();
                }
            }));
        }
        if let Some(closed) = peer_closed.as_mut() {
            while handles.iter().any(|h| !h.is_finished()) {
                if closed() {
                    ctx.cancel();
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    drop(admission);
    let results: Vec<_> = jobs
        .into_iter()
        .map(|(name, result)| match result.into_inner().unwrap() {
            Ok([ddl, imports]) => json!({"keyspace":name,"ddl_jobs":ddl,"import_jobs":imports}),
            Err(error) => json!({"keyspace":name,"error":error}),
        })
        .collect();
    Ok(json!({"keyspaces":results}))
}
