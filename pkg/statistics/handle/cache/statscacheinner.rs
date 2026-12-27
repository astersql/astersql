// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
// Licensed under the Apache License, Version 2.0.

use crate::{CacheError, StatisticsTable};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Go StatsCache: use quota-controlled LFU storage, retaining the lifetime version watermark.
pub(super) struct StatsCache {
    inner: cache_lfu::LFU,
    maxTblStatsVer: AtomicU64,
}

pub(super) fn NewStatsCache() -> Result<StatsCache, CacheError> {
    let inner = cache_lfu::NewLFU(vardef::StatsCacheMemQuota.Load())
        .map_err(|e| CacheError(e.to_string()))?;
    Ok(StatsCache {
        inner,
        maxTblStatsVer: AtomicU64::new(0),
    })
}

impl StatsCache {
    pub fn Len(&self) -> usize {
        self.inner.Len()
    }
    pub fn Get(&self, id: i64) -> (Option<Arc<StatisticsTable>>, bool) {
        let table = self.inner.Get(id);
        count(if table.is_some() { "hit" } else { "miss" });
        let found = table.is_some();
        (table, found)
    }
    pub fn Put(&self, id: i64, table: Arc<StatisticsTable>) {
        let mut attempts = 1;
        loop {
            count("update");
            if self.inner.Put(id, table.clone()) {
                self.maxTblStatsVer
                    .fetch_max(table.Version, Ordering::AcqRel);
                return;
            }
            log::warn!("fail to put the stats cache: id={id}");
            if attempts % 10 == 0 {
                log::warn!("fail to put the stats cache: id={id}");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            attempts += 1;
        }
    }
    pub fn Values(&self) -> Vec<Arc<StatisticsTable>> {
        self.inner.Values()
    }
    pub fn Cost(&self) -> i64 {
        self.inner.Cost()
    }
    pub fn SetCapacity(&self, capacity: i64) {
        self.inner.SetCapacity(capacity);
    }
    pub fn Close(&self) {
        self.inner.Close();
    }
    pub fn Version(&self) -> u64 {
        self.maxTblStatsVer.load(Ordering::Acquire)
    }
    pub fn Update(&self, tables: &[Arc<StatisticsTable>], deleted: &[i64], skip: bool) {
        for table in tables {
            count("update");
            self.inner.Put(table.PhysicalID, table.clone());
        }
        for id in deleted {
            count("del");
            self.inner.Del(*id);
        }
        if !skip {
            for table in tables {
                self.maxTblStatsVer
                    .fetch_max(table.Version, Ordering::AcqRel);
            }
        }
    }
    pub fn TriggerEvict(&self) {
        self.inner.TriggerEvict();
    }
    pub fn WaitForAsyncUpdates(&self) {
        self.inner.WaitForAsyncUpdates();
    }
}

// Reuse the package's bound Prometheus handles (initialized by the metrics subsystem).
#[allow(static_mut_refs)]
fn count(label: &str) {
    unsafe {
        let counter = match label {
            "hit" => &cache_metrics::cache_metrics::HitCounter,
            "miss" => &cache_metrics::cache_metrics::MissCounter,
            "del" => &cache_metrics::cache_metrics::DelCounter,
            _ => &cache_metrics::cache_metrics::UpdateCounter,
        };
        if let Some(counter) = counter {
            counter.inc();
        }
    }
}

#[allow(static_mut_refs)]
pub(crate) fn set_cost(cost: i64) {
    unsafe {
        if let Some(gauge) = &cache_metrics::cache_metrics::CostGauge {
            gauge.set(cost as f64);
        }
    }
}
