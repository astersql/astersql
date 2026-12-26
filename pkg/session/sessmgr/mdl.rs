// Copyright 2026 AsterSQL.

use crate::mdldef::JobMDL;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct State {
    versions: HashMap<i64, i64>,
    skipped: HashMap<i64, bool>,
    source: (bool, String),
    start_ts: u64,
    enabled: bool,
    last_log: Option<Instant>,
}

/// Shared with the schema loop. Never borrow the thread-local SQL session
/// or take its transaction lock from commit, rollback or the census.
#[derive(Default)]
pub struct TransactionMDL(Mutex<State>);

impl TransactionMDL {
    pub fn initialize(&self, start_ts: u64, enabled: bool, internal: bool, source: &str) {
        *self.0.lock().unwrap() = State {
            start_ts,
            enabled,
            source: (internal, source.into()),
            ..Default::default()
        };
    }
    pub fn enabled(&self) -> bool {
        self.0.lock().unwrap().enabled
    }
    pub fn set_request_source(&self, internal: bool, source: &str) {
        self.0.lock().unwrap().source = (internal, source.into());
    }
    pub fn request_source(&self) -> (bool, String) {
        self.0.lock().unwrap().source.clone()
    }
    pub fn record_skipped(&self, ids: impl IntoIterator<Item = i64>, read_only: bool) {
        let mut state = self.0.lock().unwrap();
        for id in ids {
            *state.skipped.entry(id).or_default() |= read_only;
        }
    }
    pub fn was_skipped(&self, id: i64) -> bool {
        self.0.lock().unwrap().skipped.contains_key(&id)
    }
    pub fn skipped_ids(&self) -> Vec<i64> {
        self.0.lock().unwrap().skipped.keys().copied().collect()
    }
    pub fn has_read_only_skip(&self) -> bool {
        self.0.lock().unwrap().skipped.values().any(|ro| *ro)
    }
    pub fn holds(&self, id: i64) -> bool {
        self.0.lock().unwrap().versions.contains_key(&id)
    }
    // Zero fences the interval before loading the latest metadata.
    pub fn begin_table(&self, id: i64) {
        self.0.lock().unwrap().versions.entry(id).or_insert(0);
    }
    pub fn finish_table(&self, id: i64, version: i64) {
        self.0.lock().unwrap().versions.insert(id, version);
    }
    pub fn remove_table(&self, id: i64) {
        self.0.lock().unwrap().versions.remove(&id);
    }
    pub fn clear(&self) {
        *self.0.lock().unwrap() = State::default();
    }
    pub fn check_jobs(&self, jobs: &mut HashMap<i64, Arc<JobMDL>>) {
        self.check_jobs_with_log(jobs, false);
    }
    pub fn check_jobs_with_log(&self, jobs: &mut HashMap<i64, Arc<JobMDL>>, print_log: bool) {
        let mut state = self.0.lock().unwrap();
        if state.versions.is_empty() {
            return;
        }
        let mut blocked = None;
        jobs.retain(|job_id, job| {
            if let Some(id) = job
                .table_ids
                .iter()
                .find(|id| state.versions.get(*id).is_some_and(|v| *v < job.ver))
            {
                blocked = Some((*job_id, *id));
                return false;
            }
            true
        });
        if print_log
            && let Some((job, table)) = blocked
            && state.start_ts != 0
            && state
                .last_log
                .is_none_or(|t| t.elapsed() > Duration::from_secs(10))
            && std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .saturating_sub(Duration::from_millis(state.start_ts >> 18))
                > Duration::from_secs(60)
        {
            state.last_log = Some(Instant::now());
            let (internal, source) = state.source.clone();
            let ts = state.start_ts;
            drop(state);
            eprintln!(
                "DDL job {job} blocked on table {table} internal={internal} requestSource={source} startTS={ts}"
            );
        }
    }
}
