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

//! Process-wide cache for the original text of redacted slow SELECT queries.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError, sync_channel,
};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Maximum number of retained entries.
pub const slowQueryCacheCapacity: usize = 50_000;
/// Maximum memory charged to retained entries. Queued writes are not charged.
pub const slowQueryCacheMaxMem: i64 = 50 * 1024 * 1024;
/// Non-blocking writer queue capacity.
pub const slowQueryCacheWriteChanSize: usize = 10;
/// Reader queue capacity.
pub const slowQueryCacheReadChanSize: usize = 100;

/// Cache identity written to and reconstructed from the slow-log row.
///
/// `f64` is represented by its exact bits so the key remains hashable while
/// preserving the value produced by slow-log formatting and parsing.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct slowQueryKey {
    pub(crate) txnStartTS: u64,
    pub(crate) queryTimeBits: u64,
    pub(crate) digest: String,
}

impl slowQueryKey {
    pub fn query_time(&self) -> f64 {
        f64::from_bits(self.queryTimeBits)
    }
}

#[derive(Clone, Debug)]
struct slowQuery {
    key: slowQueryKey,
    unredactedSQL: String,
}

#[derive(Clone, Debug)]
pub(crate) struct slowQueryCacheWriteTask {
    pub(crate) key: slowQueryKey,
    pub(crate) sql: String,
}

struct slowQueryCacheReadTask {
    keys: Vec<slowQueryKey>,
    response: SyncSender<Vec<String>>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum SlowQueryCacheReadError {
    Cancelled,
    WorkerStopped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct slowQueryCacheSnapshot {
    pub(crate) len: usize,
    pub(crate) capacity: usize,
    pub(crate) writePos: usize,
    pub(crate) frozen: bool,
    pub(crate) memoryUsage: i64,
}

struct slowQueryStore {
    slowQueries: Vec<slowQuery>,
    writePos: usize,
    frozen: bool,
    locations: HashMap<slowQueryKey, usize>,
    memoryUsage: i64,
    maxMemUsage: i64,
}

impl slowQueryStore {
    fn new(capacity: usize, max_mem_usage: i64) -> Self {
        Self {
            slowQueries: Vec::with_capacity(capacity),
            writePos: 0,
            frozen: false,
            locations: HashMap::new(),
            memoryUsage: 0,
            maxMemUsage: max_mem_usage,
        }
    }

    fn snapshot(&self) -> slowQueryCacheSnapshot {
        slowQueryCacheSnapshot {
            len: self.slowQueries.len(),
            capacity: self.slowQueries.capacity(),
            writePos: self.writePos,
            frozen: self.frozen,
            memoryUsage: self.memoryUsage,
        }
    }

    fn read(&self, keys: &[slowQueryKey]) -> Vec<String> {
        keys.iter()
            .map(|key| {
                let Some(index) = self.locations.get(key).copied() else {
                    return String::new();
                };
                self.slowQueries
                    .get(index)
                    .filter(|query| query.key == *key)
                    .map(|query| query.unredactedSQL.clone())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn write(&mut self, task: slowQueryCacheWriteTask) {
        let entry_mem_usage = getSlowQueryValueMemUsage(&task.key, &task.sql);
        if task.sql.is_empty() || entry_mem_usage > self.maxMemUsage {
            return;
        }

        if !self.frozen
            && self.slowQueries.len() < self.slowQueries.capacity()
            && self.memoryUsage.saturating_add(entry_mem_usage) <= self.maxMemUsage
        {
            self.memoryUsage += entry_mem_usage;
            self.append(task.key, task.sql);
            return;
        }

        // An empty ring remains growable so a later, smaller statement can be
        // retained. Once a non-empty ring reaches either ceiling it freezes.
        if self.slowQueries.is_empty() {
            return;
        }
        self.frozen = true;

        let delta = self.replacement_delta(self.writePos, &task.key, &task.sql);
        if self.memoryUsage.saturating_add(delta) > self.maxMemUsage {
            return;
        }
        self.memoryUsage += delta;
        self.overwrite(task.key, task.sql);
    }

    fn append(&mut self, key: slowQueryKey, sql: String) {
        self.slowQueries.push(slowQuery {
            key: key.clone(),
            unredactedSQL: sql,
        });
        self.locations.insert(key, self.slowQueries.len() - 1);
    }

    fn overwrite(&mut self, key: slowQueryKey, sql: String) {
        let index = self.writePos;
        let old_key = self.slowQueries[index].key.clone();
        if self.locations.get(&old_key).copied() == Some(index) {
            self.locations.remove(&old_key);
        }
        self.slowQueries[index] = slowQuery {
            key: key.clone(),
            unredactedSQL: sql,
        };
        self.locations.insert(key, index);
        self.writePos += 1;
        if self.writePos >= self.slowQueries.len() {
            self.writePos = 0;
        }
    }

    fn replacement_delta(&self, index: usize, key: &slowQueryKey, sql: &str) -> i64 {
        let old = &self.slowQueries[index];
        getSlowQueryValueMemUsage(key, sql)
            - getSlowQueryValueMemUsage(&old.key, &old.unredactedSQL)
    }
}

struct slowQueryCacheLifecycle {
    running: bool,
    writeSender: SyncSender<slowQueryCacheWriteTask>,
    writeReceiver: Option<Receiver<slowQueryCacheWriteTask>>,
    readSender: SyncSender<slowQueryCacheReadTask>,
    readReceiver: Option<Receiver<slowQueryCacheReadTask>>,
    stopSender: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl slowQueryCacheLifecycle {
    fn new(write_channel_size: usize) -> Self {
        let (writeSender, writeReceiver) = sync_channel(write_channel_size);
        let (readSender, readReceiver) = sync_channel(slowQueryCacheReadChanSize);
        Self {
            running: false,
            writeSender,
            writeReceiver: Some(writeReceiver),
            readSender,
            readReceiver: Some(readReceiver),
            stopSender: None,
            worker: None,
        }
    }

    fn reset_channels(&mut self, write_channel_size: usize) {
        let (write_sender, write_receiver) = sync_channel(write_channel_size);
        let (read_sender, read_receiver) = sync_channel(slowQueryCacheReadChanSize);
        self.writeSender = write_sender;
        self.writeReceiver = Some(write_receiver);
        self.readSender = read_sender;
        self.readReceiver = Some(read_receiver);
    }
}

/// One worker owns all ring mutations. Producers only enqueue tasks.
pub struct slowQueryCache {
    lifecycle: Mutex<slowQueryCacheLifecycle>,
    store: Arc<Mutex<slowQueryStore>>,
    writeChannelSize: usize,
    queuedWrites: Arc<AtomicUsize>,
    queuedReads: Arc<AtomicUsize>,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn newSlowQueryCache() -> Arc<slowQueryCache> {
    newSlowQueryCacheWithLimits(
        slowQueryCacheCapacity,
        slowQueryCacheMaxMem,
        slowQueryCacheWriteChanSize,
    )
}

pub(crate) fn newSlowQueryCacheWithLimits(
    capacity: usize,
    max_mem_usage: i64,
    write_channel_size: usize,
) -> Arc<slowQueryCache> {
    Arc::new(slowQueryCache {
        lifecycle: Mutex::new(slowQueryCacheLifecycle::new(write_channel_size)),
        store: Arc::new(Mutex::new(slowQueryStore::new(capacity, max_mem_usage))),
        writeChannelSize: write_channel_size,
        queuedWrites: Arc::new(AtomicUsize::new(0)),
        queuedReads: Arc::new(AtomicUsize::new(0)),
    })
}

static GLOBAL_SLOW_QUERY_CACHE: OnceLock<Arc<slowQueryCache>> = OnceLock::new();

pub fn globalSlowQueryCache() -> &'static Arc<slowQueryCache> {
    GLOBAL_SLOW_QUERY_CACHE.get_or_init(newSlowQueryCache)
}

/// Starts the process-wide plaintext cache worker. Diagnostic mode leaves it
/// stopped. Repeated calls do not create duplicate workers.
pub fn StartSlowQueryCache() {
    globalSlowQueryCache().start();
}

impl slowQueryCache {
    pub(crate) fn start(self: &Arc<Self>) {
        if astersql_config::diagnosticmode::Enabled() {
            return;
        }
        let mut lifecycle = lock_unpoisoned(&self.lifecycle);
        if lifecycle.running {
            return;
        }
        let Some(write_receiver) = lifecycle.writeReceiver.take() else {
            return;
        };
        let Some(read_receiver) = lifecycle.readReceiver.take() else {
            lifecycle.writeReceiver = Some(write_receiver);
            return;
        };
        let (stop_sender, stop_receiver) = sync_channel(1);
        let store = Arc::clone(&self.store);
        let queued_writes = Arc::clone(&self.queuedWrites);
        let queued_reads = Arc::clone(&self.queuedReads);
        lifecycle.running = true;
        lifecycle.stopSender = Some(stop_sender);
        lifecycle.worker = Some(thread::spawn(move || {
            slow_query_cache_worker(
                store,
                write_receiver,
                read_receiver,
                stop_receiver,
                queued_writes,
                queued_reads,
            );
        }));
    }

    pub(crate) fn stop(&self) {
        let (stop_sender, worker) = {
            let mut lifecycle = lock_unpoisoned(&self.lifecycle);
            if !lifecycle.running {
                return;
            }
            lifecycle.running = false;
            (lifecycle.stopSender.take(), lifecycle.worker.take())
        };
        if let Some(stop_sender) = stop_sender {
            let _ = stop_sender.send(());
        }
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        self.queuedWrites.store(0, Ordering::Release);
        self.queuedReads.store(0, Ordering::Release);
        lock_unpoisoned(&self.lifecycle).reset_channels(self.writeChannelSize);
    }

    pub fn checkRunning(&self) -> bool {
        lock_unpoisoned(&self.lifecycle).running
    }

    pub fn putIntoCache(&self, key: slowQueryKey, sql: String) {
        if sql.is_empty() || astersql_config::diagnosticmode::Enabled() || !self.checkRunning() {
            return;
        }
        let _ = self.tryToCache(slowQueryCacheWriteTask { key, sql });
    }

    pub(crate) fn tryToCache(&self, task: slowQueryCacheWriteTask) -> bool {
        if task.sql.is_empty() {
            return false;
        }
        let sender = lock_unpoisoned(&self.lifecycle).writeSender.clone();
        self.queuedWrites.fetch_add(1, Ordering::AcqRel);
        match sender.try_send(task) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.queuedWrites.fetch_sub(1, Ordering::AcqRel);
                false
            }
        }
    }

    pub fn getUnredactedQueries<F>(
        &self,
        keys: &[slowQueryKey],
        mut cancelled: F,
    ) -> Result<Option<Vec<String>>, SlowQueryCacheReadError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Err(SlowQueryCacheReadError::Cancelled);
        }
        if keys.is_empty() || astersql_config::diagnosticmode::Enabled() || !self.checkRunning() {
            return Ok(None);
        }

        let sender = lock_unpoisoned(&self.lifecycle).readSender.clone();
        let (response_sender, response_receiver) = sync_channel(1);
        let mut task = slowQueryCacheReadTask {
            keys: keys.to_vec(),
            response: response_sender,
        };
        loop {
            if cancelled() {
                return Err(SlowQueryCacheReadError::Cancelled);
            }
            self.queuedReads.fetch_add(1, Ordering::AcqRel);
            match sender.try_send(task) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    self.queuedReads.fetch_sub(1, Ordering::AcqRel);
                    task = returned;
                    thread::yield_now();
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.queuedReads.fetch_sub(1, Ordering::AcqRel);
                    return Err(SlowQueryCacheReadError::WorkerStopped);
                }
            }
        }

        loop {
            match response_receiver.recv_timeout(Duration::from_millis(2)) {
                Ok(values) => return Ok(Some(values)),
                Err(RecvTimeoutError::Timeout) if cancelled() => {
                    // Prefer a result that became ready with cancellation.
                    return match response_receiver.try_recv() {
                        Ok(values) => Ok(Some(values)),
                        Err(_) => Err(SlowQueryCacheReadError::Cancelled),
                    };
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(SlowQueryCacheReadError::WorkerStopped);
                }
            }
        }
    }

    pub(crate) fn handleWrite(&self, task: slowQueryCacheWriteTask) {
        lock_unpoisoned(&self.store).write(task);
    }

    pub(crate) fn handleRead(&self, keys: &[slowQueryKey]) -> Vec<String> {
        lock_unpoisoned(&self.store).read(keys)
    }

    pub(crate) fn snapshot(&self) -> slowQueryCacheSnapshot {
        lock_unpoisoned(&self.store).snapshot()
    }

    pub(crate) fn queuedWriteCount(&self) -> usize {
        self.queuedWrites.load(Ordering::Acquire)
    }

    pub(crate) fn queuedReadCount(&self) -> usize {
        self.queuedReads.load(Ordering::Acquire)
    }
}

fn slow_query_cache_worker(
    store: Arc<Mutex<slowQueryStore>>,
    write_receiver: Receiver<slowQueryCacheWriteTask>,
    read_receiver: Receiver<slowQueryCacheReadTask>,
    stop_receiver: Receiver<()>,
    queued_writes: Arc<AtomicUsize>,
    queued_reads: Arc<AtomicUsize>,
) {
    loop {
        match stop_receiver.try_recv() {
            Ok(()) | Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => {}
        }

        // Drain a waiting read before writes, matching the Go worker priority.
        match read_receiver.try_recv() {
            Ok(task) => {
                queued_reads.fetch_sub(1, Ordering::AcqRel);
                handle_read_task(&store, task);
                continue;
            }
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => {}
        }

        match write_receiver.recv_timeout(Duration::from_millis(2)) {
            Ok(task) => {
                queued_writes.fetch_sub(1, Ordering::AcqRel);
                if let Ok(read_task) = read_receiver.try_recv() {
                    queued_reads.fetch_sub(1, Ordering::AcqRel);
                    handle_read_task(&store, read_task);
                }
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    lock_unpoisoned(&store).write(task);
                }));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn handle_read_task(store: &Mutex<slowQueryStore>, task: slowQueryCacheReadTask) {
    let values = lock_unpoisoned(store).read(&task.keys);
    let _ = task.response.send(values);
}

/// Retained bytes for one entry. The index map and preallocated vector are not
/// charged, matching the Go cache accounting boundary.
pub(crate) fn getSlowQueryValueMemUsage(key: &slowQueryKey, sql: &str) -> i64 {
    std::mem::size_of::<slowQuery>() as i64 + key.digest.len() as i64 + sql.len() as i64
}

pub fn slowQueryKeyOf(txn_start_ts: u64, query_time: f64, digest: &str) -> slowQueryKey {
    let digest = digest.chars().take(10).collect();
    slowQueryKey {
        txnStartTS: txn_start_ts,
        queryTimeBits: query_time.to_bits(),
        digest,
    }
}

/// Converts a duration to exactly the float written as `Query_time`.
pub fn slowQueryTimeKey(query_time: Duration) -> f64 {
    query_time.as_secs_f64()
}
