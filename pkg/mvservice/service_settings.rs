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
    backpressure::{CPUMemBackpressureController, TaskBackpressureController},
    server_maintainer::Cancellation,
    service::{Helper, MVService},
    task_handler::SessionPool,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

pub const DEFAULT_MV_REFRESH_TASK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_MV_PURGE_TASK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(crate) const DEFAULT_MV_REFRESH_TASK_CONCURRENCY_RATIO: f64 = 0.6;
pub(crate) const DEFAULT_MV_FETCH_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_MV_BASIC_INTERVAL: Duration = Duration::from_secs(1);
pub(crate) const DEFAULT_SERVER_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_MV_TASK_RETRY_BASE: Duration = Duration::from_secs(10);
pub(crate) const DEFAULT_MV_TASK_RETRY_MAX: Duration = Duration::from_secs(120);
pub(crate) const DEFAULT_MLOG_ANALYZE_TASK_CONCURRENCY: usize = 2;
pub(crate) const DEFAULT_MV_HISTORY_GC_INTERVAL: Duration = Duration::from_secs(20 * 60);
pub const DEFAULT_MV_HISTORY_GC_RETENTION: Duration = Duration::from_secs(365 * 24 * 3600);
pub const DEFAULT_MV_HISTORY_GC_MAX_RECORDS: u64 = 1_000_000;
pub(crate) const DEFAULT_CH_REPLICAS: isize = 100;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TaskBackpressureConfig {
    pub cpu_threshold: f64,
    pub mem_threshold: f64,
    pub delay: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    pub task_max_concurrency: usize,
    pub refresh_task_concurrency_ratio: f64,
    pub refresh_task_timeout: Duration,
    pub purge_task_timeout: Duration,
    pub mlog_analyze_task_concurrency: usize,
    pub fetch_interval: Duration,
    pub basic_interval: Duration,
    pub server_refresh_interval: Duration,
    pub retry_base_delay: Duration,
    pub retry_max_delay: Duration,
    pub mview_refresh_hist_retention: Duration,
    pub mlog_purge_hist_retention: Duration,
    pub server_consistent_hash_replicas: isize,
    pub task_backpressure: TaskBackpressureConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            task_max_concurrency: default_mv_task_max_concurrency(),
            refresh_task_concurrency_ratio: DEFAULT_MV_REFRESH_TASK_CONCURRENCY_RATIO,
            refresh_task_timeout: DEFAULT_MV_REFRESH_TASK_TIMEOUT,
            purge_task_timeout: DEFAULT_MV_PURGE_TASK_TIMEOUT,
            mlog_analyze_task_concurrency: DEFAULT_MLOG_ANALYZE_TASK_CONCURRENCY,
            fetch_interval: DEFAULT_MV_FETCH_INTERVAL,
            basic_interval: DEFAULT_MV_BASIC_INTERVAL,
            server_refresh_interval: DEFAULT_SERVER_REFRESH_INTERVAL,
            retry_base_delay: DEFAULT_MV_TASK_RETRY_BASE,
            retry_max_delay: DEFAULT_MV_TASK_RETRY_MAX,
            mview_refresh_hist_retention: DEFAULT_MV_HISTORY_GC_RETENTION,
            mlog_purge_hist_retention: DEFAULT_MV_HISTORY_GC_RETENTION,
            server_consistent_hash_replicas: DEFAULT_CH_REPLICAS,
            task_backpressure: TaskBackpressureConfig::default(),
        }
    }
}

pub fn default_mv_service_config() -> Config {
    Config::default()
}

pub fn default_mv_task_max_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(2)
        .max(2)
}

pub(crate) fn normalize_mv_service_config(mut config: Config) -> Config {
    let defaults = Config::default();
    if config.task_max_concurrency == 0 {
        config.task_max_concurrency = defaults.task_max_concurrency;
    }
    config.task_max_concurrency = config.task_max_concurrency.max(2);
    if !(0.0 < config.refresh_task_concurrency_ratio && config.refresh_task_concurrency_ratio < 1.0)
    {
        config.refresh_task_concurrency_ratio = defaults.refresh_task_concurrency_ratio;
    }
    if config.fetch_interval.is_zero() {
        config.fetch_interval = defaults.fetch_interval;
    }
    if config.basic_interval.is_zero() {
        config.basic_interval = defaults.basic_interval;
    }
    if config.server_refresh_interval.is_zero() {
        config.server_refresh_interval = defaults.server_refresh_interval;
    }
    if config.retry_base_delay.is_zero() {
        config.retry_base_delay = defaults.retry_base_delay;
    }
    if config.retry_max_delay.is_zero() {
        config.retry_max_delay = defaults.retry_max_delay;
    }
    if config.mview_refresh_hist_retention.is_zero() {
        config.mview_refresh_hist_retention = defaults.mview_refresh_hist_retention;
    }
    if config.mlog_purge_hist_retention.is_zero() {
        config.mlog_purge_hist_retention = defaults.mlog_purge_hist_retention;
    }
    if config.server_consistent_hash_replicas <= 0 {
        config.server_consistent_hash_replicas = defaults.server_consistent_hash_replicas;
    }
    if config.mlog_analyze_task_concurrency == 0 {
        config.mlog_analyze_task_concurrency = defaults.mlog_analyze_task_concurrency;
    }
    config
}

pub(crate) fn split_task_concurrency(total: usize, refresh_ratio: f64) -> (usize, usize) {
    let total = total.max(2);
    let ratio = if 0.0 < refresh_ratio && refresh_ratio < 1.0 {
        refresh_ratio
    } else {
        DEFAULT_MV_REFRESH_TASK_CONCURRENCY_RATIO
    };
    let mut refresh = ((total as f64) * ratio).round() as usize;
    refresh = refresh.clamp(1, total - 1);
    (refresh, total - refresh)
}

impl MVService {
    pub fn new(
        ctx: Cancellation,
        session_pool: Arc<dyn SessionPool>,
        helper: Arc<dyn Helper>,
        config: Config,
    ) -> Arc<Self> {
        Self::new_with_config(
            ctx,
            session_pool,
            helper,
            normalize_mv_service_config(config),
        )
    }

    pub fn set_task_max_concurrency(self: &Arc<Self>, max_concurrency: usize) {
        let total = if max_concurrency == 0 {
            default_mv_task_max_concurrency()
        } else {
            max_concurrency.max(2)
        };
        let (refresh, purge) = split_task_concurrency(total, self.refresh_task_concurrency_ratio());
        self.refresh_concurrency.store(refresh, Ordering::SeqCst);
        self.purge_concurrency.store(purge, Ordering::SeqCst);
        self.refresh_executor.set_max_concurrency(refresh as isize);
        self.purge_executor.set_max_concurrency(purge as isize);
    }

    pub fn set_refresh_task_concurrency_ratio(self: &Arc<Self>, ratio: f64) {
        let ratio = if 0.0 < ratio && ratio < 1.0 {
            ratio
        } else {
            DEFAULT_MV_REFRESH_TASK_CONCURRENCY_RATIO
        };
        self.refresh_task_concurrency_ratio_bits
            .store(ratio.to_bits(), Ordering::SeqCst);
        let total = self.refresh_concurrency.load(Ordering::SeqCst)
            + self.purge_concurrency.load(Ordering::SeqCst);
        let (refresh, purge) = split_task_concurrency(total.max(2), ratio);
        self.refresh_concurrency.store(refresh, Ordering::SeqCst);
        self.purge_concurrency.store(purge, Ordering::SeqCst);
        self.refresh_executor.set_max_concurrency(refresh as isize);
        self.purge_executor.set_max_concurrency(purge as isize);
    }

    pub fn refresh_task_concurrency_ratio(&self) -> f64 {
        let ratio = f64::from_bits(
            self.refresh_task_concurrency_ratio_bits
                .load(Ordering::SeqCst),
        );
        if 0.0 < ratio && ratio < 1.0 {
            ratio
        } else {
            DEFAULT_MV_REFRESH_TASK_CONCURRENCY_RATIO
        }
    }

    pub fn task_concurrency(&self) -> (usize, usize) {
        (
            self.refresh_concurrency.load(Ordering::SeqCst),
            self.purge_concurrency.load(Ordering::SeqCst),
        )
    }

    pub fn set_fetch_interval(&self, interval: Duration) -> Result<(), String> {
        if interval.is_zero() {
            return Err("fetch interval must be positive".to_owned());
        }
        if interval < Duration::from_millis(1) {
            return Err("fetch interval must be at least 1ms".to_owned());
        }
        self.fetch_interval_millis
            .store(interval.as_millis() as i64, Ordering::SeqCst);
        Ok(())
    }

    pub fn fetch_interval(&self) -> Duration {
        let millis = self.fetch_interval_millis.load(Ordering::SeqCst);
        if millis <= 0 {
            DEFAULT_MV_FETCH_INTERVAL
        } else {
            Duration::from_millis(millis as u64)
        }
    }

    pub fn set_retry_delay_config(
        &self,
        base_delay: Duration,
        max_delay: Duration,
    ) -> Result<(), String> {
        if base_delay < Duration::from_millis(1) || max_delay < Duration::from_millis(1) {
            return Err("retry delay must be at least 1ms".to_owned());
        }
        if base_delay > max_delay {
            return Err("retry base delay must be less than or equal to max delay".to_owned());
        }
        self.retry_base_delay_millis
            .store(base_delay.as_millis() as i64, Ordering::SeqCst);
        self.retry_max_delay_millis
            .store(max_delay.as_millis() as i64, Ordering::SeqCst);
        Ok(())
    }

    pub fn retry_delay_config(&self) -> (Duration, Duration) {
        let base = self.retry_base_delay_millis.load(Ordering::SeqCst);
        let max = self.retry_max_delay_millis.load(Ordering::SeqCst);
        let base = if base <= 0 {
            DEFAULT_MV_TASK_RETRY_BASE
        } else {
            Duration::from_millis(base as u64)
        };
        let mut max = if max <= 0 {
            DEFAULT_MV_TASK_RETRY_MAX
        } else {
            Duration::from_millis(max as u64)
        };
        if max < base {
            max = base;
        }
        (base, max)
    }

    pub fn set_task_backpressure_config(
        &self,
        config: TaskBackpressureConfig,
    ) -> Result<(), String> {
        if !(0.0..=1.0).contains(&config.cpu_threshold) {
            return Err("cpu threshold out of range".to_owned());
        }
        if !(0.0..=1.0).contains(&config.mem_threshold) {
            return Err("memory threshold out of range".to_owned());
        }
        let controller = if config.cpu_threshold > 0.0 || config.mem_threshold > 0.0 {
            Some(Arc::new(CPUMemBackpressureController::new(
                config.cpu_threshold,
                config.mem_threshold,
                config.delay,
            )) as Arc<dyn TaskBackpressureController>)
        } else {
            None
        };
        self.set_task_backpressure_controller(controller);
        *self.backpressure_config.write().unwrap() = config;
        Ok(())
    }

    pub fn task_backpressure_config(&self) -> TaskBackpressureConfig {
        *self.backpressure_config.read().unwrap()
    }

    pub fn set_task_backpressure_controller(
        &self,
        controller: Option<Arc<dyn TaskBackpressureController>>,
    ) {
        self.refresh_executor
            .set_backpressure_controller(controller.clone());
        self.purge_executor
            .set_backpressure_controller(controller.clone());
        self.mlog_analyze_executor
            .set_backpressure_controller(controller);
    }

    pub fn set_mview_refresh_hist_retention(&self, retention: Duration) -> Result<(), String> {
        self.set_history_retention(&self.refresh_hist_retention_millis, retention)
    }

    pub fn set_mlog_purge_hist_retention(&self, retention: Duration) -> Result<(), String> {
        self.set_history_retention(&self.purge_hist_retention_millis, retention)
    }

    fn set_history_retention(
        &self,
        target: &std::sync::atomic::AtomicU64,
        retention: Duration,
    ) -> Result<(), String> {
        if retention.is_zero() {
            return Err("history gc retention must be positive".to_owned());
        }
        if retention < Duration::from_millis(1) {
            return Err("history gc retention must be at least 1ms".to_owned());
        }
        let millis = u64::try_from(retention.as_millis())
            .map_err(|_| "history gc retention exceeds the supported range".to_owned())?;
        target.store(millis, Ordering::SeqCst);
        self.reschedule_history_gc_earlier(self.history_gc_interval());
        Ok(())
    }

    pub fn history_gc_retentions(&self) -> (Duration, Duration) {
        (
            Duration::from_millis(self.refresh_hist_retention_millis.load(Ordering::SeqCst)),
            Duration::from_millis(self.purge_hist_retention_millis.load(Ordering::SeqCst)),
        )
    }

    pub(crate) fn history_gc_interval(&self) -> Duration {
        let (refresh, purge) = self.history_gc_retentions();
        (refresh.min(purge) / 100).clamp(Duration::from_secs(1), DEFAULT_MV_HISTORY_GC_INTERVAL)
    }

    pub(crate) fn retry_delay(&self, retry_count: i64) -> Duration {
        let (base, max) = self.retry_delay_config();
        calc_retry_delay(retry_count, base, max)
    }
}

pub(crate) fn calc_retry_delay(
    retry_count: i64,
    base_delay: Duration,
    max_delay: Duration,
) -> Duration {
    if retry_count <= 0 {
        return base_delay;
    }
    let mut delay = base_delay;
    for _ in 1..retry_count {
        delay = delay.saturating_mul(2).min(max_delay);
        if delay == max_delay {
            break;
        }
    }
    delay
}
