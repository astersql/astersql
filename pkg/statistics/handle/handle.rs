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

// 统计信息句柄（Handle）：缓存、持久化增量与 ANALYZE 发布。
//
// 对应 TiDB `statistics/handle` 的核心运行时对象：维护物理表级 `TableStats`
// 缓存，协调 delta 刷盘、列使用统计、ANALYZE 作业。
// 优化器通过此处拿到的直方图/TopN/NDV 等做代价估算与索引选择。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

pub use astersql_statistics_handle_util::{LeaseGetter, LeaseHolder};
use std::sync::Arc;
use std::time::Duration;

pub use crate::runtime_stats::{RuntimeAnalyzeJob, RuntimeColumnUsage};

/// etcd 上统计 owner 竞选使用的 key。
pub const STATS_OWNER_KEY: &str = "/tidb/stats/owner";
/// 统计子系统日志/提示前缀。
pub const STATS_PROMPT: &str = "stats";
/// 伪统计（pseudo stats）分区缓存上限，避免未 ANALYZE 的分区无限膨胀缓存。
pub const PSEUDO_PARTITION_CACHE_LIMIT: usize = 64;
/// 非强制刷盘时，修改行占比达到该阈值才触发 stats delta dump。
pub const DEFAULT_DUMP_STATS_DELTA_RATIO: f64 = 1.0 / 10_000.0;

// 以 f64 位型原子存储进程级 dump 阈值，便于无锁读写。
static DUMP_STATS_DELTA_RATIO_BITS: AtomicU64 =
    AtomicU64::new(DEFAULT_DUMP_STATS_DELTA_RATIO.to_bits());

/// Returns the process-wide threshold used for non-forced delta dumps.
/// 返回进程级非强制 delta 刷盘阈值。
pub fn dump_stats_delta_ratio() -> f64 {
    f64::from_bits(DUMP_STATS_DELTA_RATIO_BITS.load(Ordering::Acquire))
}

/// Sets the process-wide Go-compatible `usage.DumpStatsDeltaRatio`.
/// 设置进程级 Go 兼容的 `usage.DumpStatsDeltaRatio`。
pub fn set_dump_stats_delta_ratio(ratio: f64) {
    assert!(
        ratio.is_finite() && ratio >= 0.0,
        "statistics delta ratio must be finite and non-negative"
    );
    DUMP_STATS_DELTA_RATIO_BITS.store(ratio.to_bits(), Ordering::Release);
}

/// Go-compatible helper for tests which previously assigned
/// `usage.DumpStatsDeltaRatio`.
/// Go 风格导出名：测试中直接赋值 `usage.DumpStatsDeltaRatio` 的兼容入口。
pub fn SetDumpStatsDeltaRatio(ratio: f64) {
    set_dump_stats_delta_ratio(ratio);
}

/// 将 dump 阈值恢复为默认值。
pub fn ResetDumpStatsDeltaRatio() {
    set_dump_stats_delta_ratio(DEFAULT_DUMP_STATS_DELTA_RATIO);
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// 统计句柄统一错误类型。
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Stable table identity shared by Domain, session execution and the canonical handle.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct StatsTableKey {
    pub database: String,
    pub table: String,
    pub table_id: i64,
}

impl StatsTableKey {
    pub fn new(database: &str, table: &str, table_id: i64) -> Self {
        Self {
            database: database.to_lowercase(),
            table: table.to_lowercase(),
            table_id,
        }
    }
}

/// A `stats_meta`-style row exposed by the canonical handle runtime.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StatsMetaRow {
    pub database: String,
    pub table: String,
    pub table_id: i64,
    pub version: u64,
    pub modify_count: i64,
    pub row_count: i64,
}

/// Production ANALYZE/meta boundary implemented by the canonical handle.
pub trait AnalyzeStatsStorage {
    fn register_table_stats(&mut self, table_id: i64) -> Result<(), Error>;
    fn record_table_mutation(
        &mut self,
        table_id: i64,
        row_delta: i64,
        modified_rows: i64,
    ) -> Result<(), Error>;
    fn analyze_table_stats(&mut self, table_id: i64) -> Result<u64, Error>;
}

/// 挂载统计收集器到执行器（当前为透传占位，保持与 Go API 对称）。
pub fn attach_stats_collector<T>(executor: T) -> T {
    executor
}

/// 从执行器卸载统计收集器（当前为透传占位）。
pub fn detach_stats_collector<T>(executor: T) -> T {
    executor
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// 临时表类型：无 / 会话本地 / 全局临时表。
pub enum TemporaryTableType {
    #[default]
    None,
    Local,
    Global,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// 表元信息摘要，供伪统计生成与系统库判定使用。
pub struct TableInfo {
    pub id: i64,
    pub database_id: i64,
    pub partitioned: bool,
    pub temporary: TemporaryTableType,
    pub index_ids: Vec<i64>,
    pub column_ids: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
/// 单索引统计：NDV、TopN、直方图桶、CMSketch 加载状态等。
pub struct IndexStats {
    pub analyzed: bool,
    pub stats_version: i64,
    pub version: u64,
    pub ndv: i64,
    pub null_count: i64,
    /// 索引键编码的总字节数，对应 `mysql.stats_histograms.tot_col_size`。
    pub total_column_size: i64,
    pub correlation: f64,
    pub cms_loaded: bool,
    pub top_n: Vec<(Vec<u8>, u64)>,
    pub buckets: Vec<Bucket>,
    pub fully_loaded: bool,
    pub fm_sketch: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq)]
/// 单列统计：NDV、空值数、TopN、直方图与 FMSketch 等。
pub struct ColumnStats {
    pub analyzed_or_synthesized: bool,
    pub stats_version: i64,
    pub ndv: i64,
    pub null_count: i64,
    pub total_column_size: i64,
    pub version: u64,
    pub loaded_or_evicted: bool,
    pub field_type: u8,
    pub correlation: f64,
    pub average_size: f64,
    pub top_n: Vec<(Vec<u8>, u64)>,
    pub buckets: Vec<Bucket>,
    pub fm_sketch: Vec<u8>,
}

impl ColumnStats {
    /// 列统计是否已 ANALYZE 或经合成初始化。
    pub fn IsStatsInitialized(&self) -> bool {
        self.analyzed_or_synthesized
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// 直方图桶：累计行数、上界重复次数、上下界编码与桶内 NDV。
pub struct Bucket {
    pub count: i64,
    pub repeats: i64,
    pub lower: Vec<u8>,
    pub upper: Vec<u8>,
    pub ndv: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
/// 物理表（含分区）级统计快照：行数、修改计数、列/索引统计集合。
pub struct TableStats {
    pub physical_id: i64,
    pub pseudo: bool,
    pub initialized: bool,
    pub version: u64,
    pub modify_count: i64,
    pub realtime_count: i64,
    /// Row count captured at the last ANALYZE. Used as the auto-analyze ratio
    /// denominator (`NeedAnalyzeTable` / `GetAnalyzeRowCount` in Go).
    pub analyze_count: i64,
    pub last_analyze_version: u64,
    pub last_stats_hist_version: u64,
    pub stats_version: i64,
    pub indexes: HashMap<i64, IndexStats>,
    pub columns: HashMap<i64, ColumnStats>,
    pub pre_scalar_ready: bool,
}

impl TableStats {
    /// 构造伪统计：未真实 ANALYZE 时供优化器兜底使用。
    pub fn pseudo(table_id: i64) -> Self {
        Self {
            physical_id: table_id,
            pseudo: true,
            initialized: true,
            ..Self::default()
        }
    }

    /// 粗估本表统计占用的内存字节数，供缓存容量控制。
    pub fn estimated_memory(&self) -> i64 {
        let top_n = self
            .indexes
            .values()
            .map(|index| index.top_n.len() as i64 * 32)
            .sum::<i64>();
        let buckets = self
            .indexes
            .values()
            .map(|index| index.buckets.len() as i64 * 64)
            .sum::<i64>();
        let column_top_n = self
            .columns
            .values()
            .map(|column| column.top_n.len() as i64 * 32)
            .sum::<i64>();
        let column_buckets = self
            .columns
            .values()
            .map(|column| column.buckets.len() as i64 * 64)
            .sum::<i64>();
        256 + self.columns.len() as i64 * 128
            + self.indexes.len() as i64 * 192
            + top_n
            + buckets
            + column_top_n
            + column_buckets
    }
}

#[derive(Clone, Debug)]
/// 物理表 ID 到 `TableStats` 的内存缓存。
pub struct StatsCache {
    tables: HashMap<i64, TableStats>,
    closed: bool,
    capacity_bytes: i64,
}

impl Default for StatsCache {
    fn default() -> Self {
        Self {
            tables: HashMap::new(),
            closed: false,
            capacity_bytes: i64::MAX,
        }
    }
}

impl StatsCache {
    /// 按物理表 ID 查询统计。
    pub fn get(&self, physical_id: i64) -> Option<&TableStats> {
        self.tables.get(&physical_id)
    }

    /// 按物理表 ID 可变查询统计。
    pub fn get_mut(&mut self, physical_id: i64) -> Option<&mut TableStats> {
        self.tables.get_mut(&physical_id)
    }

    /// 写入或覆盖一张物理表的统计。
    pub fn put(&mut self, table: TableStats) {
        self.tables.insert(table.physical_id, table);
    }

    /// 缓存中的表数量。
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// 缓存是否为空。
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// 清空全部缓存条目。
    /// 清空缓存与 DDL 队列，并重置后端会话统计列表。
    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// 遍历缓存中的统计引用。
    pub fn values(&self) -> impl Iterator<Item = &TableStats> {
        self.tables.values()
    }

    /// 可变遍历缓存中的统计。
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut TableStats> {
        self.tables.values_mut()
    }

    /// 取出并清空全部缓存条目。
    pub fn drain(&mut self) -> impl Iterator<Item = TableStats> + '_ {
        self.tables.drain().map(|(_, table)| table)
    }

    /// 当前缓存估计内存占用总和。
    pub fn memory_consumed(&self) -> i64 {
        self.tables.values().map(TableStats::estimated_memory).sum()
    }

    /// 设置缓存容量上限（字节）。
    pub fn set_capacity(&mut self, capacity_bytes: i64) {
        self.capacity_bytes = capacity_bytes.max(0);
    }

    /// 返回缓存容量上限。
    pub fn capacity(&self) -> i64 {
        self.capacity_bytes
    }

    /// 等待异步统计更新完成（占位，与 Go API 对齐）。
    pub fn wait_for_async_updates(&self) {}

    /// 标记缓存已关闭。
    /// 关闭连接池、缓存、用量与自动分析子系统。
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// 缓存是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

/// Handle 依赖的后端能力：系统库判定、delta 刷盘、worker 启停等。
pub trait HandleBackend {
    fn memory_schema_id(&self, database_id: i64) -> bool;
    fn system_schema(&mut self, database_id: i64) -> Result<bool, Error>;
    fn reset_session_stats_list(&mut self);
    fn dump_stats_delta(&mut self, dump_all: bool) -> Result<(), Error>;
    fn warn_flush_error(&mut self, _error: &Error) {}
    fn start_usage_worker(&mut self);
    fn close_pool(&mut self);
    fn close_usage(&mut self);
    fn close_auto_analyze(&mut self);
    fn register_ddl_handler(&mut self) {}
}

/// 统计子系统主句柄：缓存、后端、DDL 事件队列与 ANALYZE 作业。
pub struct Handle<B> {
    pub(crate) cache: StatsCache,
    pub(crate) backend: B,
    ddl_events: VecDeque<String>,
    table_stats: TableStatsGetter,
    pub init_stats_done: bool,
    next_stats_version: u64,
    column_usage: HashMap<(i64, i64), RuntimeColumnUsage>,
    analyze_jobs: Vec<RuntimeAnalyzeJob>,
    lease: Arc<LeaseHolder>,
}

impl<B: HandleBackend> Handle<B> {
    /// 创建统计句柄；非测试且存在 DDL notifier 时注册 DDL 处理器。
    pub fn new(backend: B, notifier_present: bool, in_test: bool) -> Result<Self, Error> {
        Self::new_with_lease(backend, Duration::ZERO, notifier_present, in_test)
    }

    pub fn new_with_lease(
        mut backend: B,
        lease: Duration,
        notifier_present: bool,
        in_test: bool,
    ) -> Result<Self, Error> {
        if notifier_present && !in_test {
            backend.register_ddl_handler();
        }
        Ok(Self {
            cache: StatsCache::default(),
            backend,
            ddl_events: VecDeque::with_capacity(1_000),
            table_stats: TableStatsGetter::default(),
            init_stats_done: false,
            next_stats_version: 0,
            column_usage: HashMap::new(),
            analyze_jobs: Vec::new(),
            lease: Arc::new(LeaseHolder::new(lease)),
        })
    }

    /// 只读访问统计缓存。
    pub fn cache(&self) -> &StatsCache {
        &self.cache
    }

    /// 可变访问统计缓存。
    pub fn cache_mut(&mut self) -> &mut StatsCache {
        &mut self.cache
    }

    /// 只读访问后端。
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// 可变访问后端。
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Configures the statistics lease used by callers that coordinate cache
    /// refreshes with asynchronous statistics loading.
    /// 设置统计租约（lease），用于与异步加载协调缓存刷新。
    pub fn set_lease(&mut self, lease: Duration) {
        self.lease.set_lease_for_test(lease);
    }

    /// 返回当前统计租约。
    pub fn lease(&self) -> Duration {
        self.lease.lease()
    }

    pub fn lease_getter(&self) -> Arc<dyn LeaseGetter> {
        self.lease.clone()
    }

    /// Persists pending statistics deltas through the configured backend.
    /// 通过后端将待刷的统计增量持久化；`force` 为真时忽略占比阈值。
    pub fn dump_stats_delta_to_kv(&mut self, force: bool) -> Result<(), Error> {
        self.backend.dump_stats_delta(force)
    }

    /// 按表 ID 取缓存中的统计元数据。
    pub fn stats_meta(&self, table_id: i64) -> Option<&TableStats> {
        self.cache.get(table_id)
    }

    /// 返回缓存中全部表统计的克隆列表。
    pub fn stats_meta_rows(&self) -> Vec<TableStats> {
        self.cache.values().cloned().collect()
    }

    /// 用已落库的 meta 字段回写缓存中对应表的版本与计数。
    pub fn apply_persisted_stats_meta(
        &mut self,
        table_id: i64,
        version: u64,
        count: i64,
        modify_count: i64,
        last_histogram_version: u64,
    ) {
        let Some(stats) = self.cache.get_mut(table_id) else {
            return;
        };
        stats.version = version;
        stats.realtime_count = count;
        stats.modify_count = modify_count;
        stats.last_stats_hist_version = last_histogram_version;
    }

    /// ANALYZE 只借用结果发布、版本分配与作业记录所需的状态。
    pub fn analyze_handle(&mut self) -> AnalyzeHandle<'_> {
        AnalyzeHandle {
            cache: &mut self.cache,
            next_stats_version: &mut self.next_stats_version,
            analyze_jobs: &mut self.analyze_jobs,
        }
    }

    pub fn allocate_stats_version(&mut self) -> u64 {
        self.analyze_handle().allocate_stats_version()
    }

    pub fn publish_runtime_stats(
        &mut self,
        version: u64,
        profiles: Vec<TableStats>,
        jobs: Vec<RuntimeAnalyzeJob>,
    ) -> Result<(), Error> {
        self.analyze_handle()
            .publish_runtime_stats(version, profiles, jobs)
    }

    /// 批量应用行增量/修改计数并推进版本。
    pub fn flush_runtime_stats_deltas(
        &mut self,
        deltas: &[(i64, (i64, i64))],
    ) -> Result<u64, Error> {
        for (physical_id, (_, modified_rows)) in deltas {
            if *modified_rows < 0 {
                return Err(Error("modified row count must not be negative".to_owned()));
            }
            if self.cache.get(*physical_id).is_none() {
                return Err(Error(format!("unknown statistics table {physical_id}")));
            }
        }
        let version = self.next_stats_version.saturating_add(1);
        let mut next_cache = self.cache.clone();
        for (physical_id, (row_delta, modified_rows)) in deltas {
            let stats = next_cache
                .tables
                .get_mut(physical_id)
                .expect("validated statistics table disappeared");
            stats.realtime_count = stats.realtime_count.saturating_add(*row_delta).max(0);
            stats.modify_count = stats.modify_count.saturating_add(*modified_rows);
            stats.version = version;
        }
        self.cache = next_cache;
        self.next_stats_version = version;
        Ok(version)
    }

    /// 将单表已持久化的 delta 应用到缓存并分配新版本。
    pub fn apply_persisted_stats_delta(
        &mut self,
        physical_id: i64,
        row_delta: i64,
        modified_rows: i64,
    ) -> Result<u64, Error> {
        let version = self.next_stats_version.saturating_add(1);
        let stats = self
            .cache
            .get_mut(physical_id)
            .ok_or_else(|| Error(format!("unknown statistics table {physical_id}")))?;
        stats.realtime_count = stats.realtime_count.saturating_add(row_delta).max(0);
        stats.modify_count = stats.modify_count.saturating_add(modified_rows);
        stats.version = version;
        self.next_stats_version = version;
        Ok(version)
    }

    /// 仅推进某表的统计版本号（不改行数）。
    pub fn touch_stats_version(&mut self, physical_id: i64) -> Result<u64, Error> {
        let version = self.next_stats_version.saturating_add(1);
        let stats = self
            .cache
            .get_mut(physical_id)
            .ok_or_else(|| Error(format!("unknown statistics table {physical_id}")))?;
        stats.version = version;
        self.next_stats_version = version;
        Ok(version)
    }

    /// 记录列统计使用情况（供谓词列/自动分析决策）。
    pub fn record_column_usage(&mut self, usage: RuntimeColumnUsage) {
        self.column_usage
            .insert((usage.table_id, usage.column_id), usage);
    }

    /// 返回当前记录的全部列使用信息。
    pub fn column_usage(&self) -> Vec<RuntimeColumnUsage> {
        self.column_usage.values().cloned().collect()
    }

    /// `DELETE FROM mysql.column_stats_usage`.
    /// 清空列使用统计（对应 `DELETE FROM mysql.column_stats_usage`）。
    pub fn clear_column_usage(&mut self) {
        self.column_usage.clear();
    }

    /// 返回已记录的 ANALYZE 作业列表。
    pub fn analyze_jobs(&self) -> Vec<RuntimeAnalyzeJob> {
        self.analyze_jobs.clone()
    }

    /// 清空 ANALYZE 作业列表。
    pub fn clear_analyze_jobs(&mut self) {
        self.analyze_jobs.clear();
    }

    pub fn record_analyze_jobs(&mut self, jobs: Vec<RuntimeAnalyzeJob>) {
        self.analyze_handle().record_analyze_jobs(jobs);
    }

    /// 从缓存与列使用中移除物理表。
    pub fn remove_tables(&mut self, physical_ids: &[i64]) {
        for physical_id in physical_ids {
            self.cache.tables.remove(physical_id);
            self.column_usage
                .retain(|(table_id, _), _| table_id != physical_id);
        }
    }

    /// 按提交后的元数据集合对齐缓存：淘汰多余表并合并保留表的列/索引集合。
    pub fn reconcile_cache_profiles(&mut self, profiles: Vec<TableStats>) {
        let retained = profiles
            .iter()
            .map(|profile| profile.physical_id)
            .collect::<HashSet<_>>();
        let stale = self
            .cache
            .tables
            .keys()
            .copied()
            .filter(|physical_id| !retained.contains(physical_id))
            .collect::<Vec<_>>();
        self.remove_tables(&stale);
        for profile in profiles {
            if let Some(existing) = self.cache.tables.remove(&profile.physical_id) {
                let mut merged = existing;
                merged.pseudo = profile.pseudo;
                merged.initialized = profile.initialized;
                merged.version = profile.version;
                merged.modify_count = profile.modify_count;
                merged.realtime_count = profile.realtime_count;
                merged.last_analyze_version = profile.last_analyze_version;
                merged.last_stats_hist_version = profile.last_stats_hist_version;
                merged
                    .columns
                    .retain(|column_id, _| profile.columns.contains_key(column_id));
                merged
                    .indexes
                    .retain(|index_id, _| profile.indexes.contains_key(index_id));
                for (column_id, column) in &profile.columns {
                    if let Some(existing) = merged.columns.get_mut(column_id) {
                        existing.analyzed_or_synthesized = column.analyzed_or_synthesized;
                        if !self.lease.lease().is_zero() && existing.stats_version != 0 {
                            existing.loaded_or_evicted = false;
                            existing.buckets.clear();
                            existing.top_n.clear();
                        }
                    } else {
                        merged.columns.insert(*column_id, column.clone());
                    }
                }
                for (index_id, index) in &profile.indexes {
                    if let Some(existing) = merged.indexes.get_mut(index_id) {
                        existing.analyzed = index.analyzed;
                        if !self.lease.lease().is_zero() && existing.stats_version != 0 {
                            existing.fully_loaded = false;
                            existing.buckets.clear();
                            existing.top_n.clear();
                        }
                    } else {
                        merged.indexes.insert(*index_id, index.clone());
                    }
                }
                self.cache.put(merged);
            } else {
                self.cache.put(profile);
            }
        }
    }

    /// Merges persisted profiles for a selected set of physical tables.
    ///
    /// Unlike [`Self::reconcile_cache_profiles`], this preserves unrelated
    /// cache entries.  Bootstrap's lite-init path uses that property when it
    /// is asked to load only a caller-provided table-ID set.
    /// 合并指定物理表的持久化配置文件，保留缓存中无关表项（lite-init 用）。
    pub fn merge_cache_profiles(&mut self, profiles: Vec<TableStats>) {
        for profile in profiles {
            if let Some(existing) = self.cache.tables.get_mut(&profile.physical_id) {
                existing.pseudo = profile.pseudo;
                existing.initialized = profile.initialized;
                existing.version = profile.version;
                existing.modify_count = profile.modify_count;
                existing.realtime_count = profile.realtime_count;
                existing.last_analyze_version = profile.last_analyze_version;
                existing.last_stats_hist_version = profile.last_stats_hist_version;
                existing
                    .columns
                    .retain(|column_id, _| profile.columns.contains_key(column_id));
                existing
                    .indexes
                    .retain(|index_id, _| profile.indexes.contains_key(index_id));
                for (column_id, column) in &profile.columns {
                    existing
                        .columns
                        .entry(*column_id)
                        .or_insert_with(|| column.clone());
                }
                for (index_id, index) in &profile.indexes {
                    existing
                        .indexes
                        .entry(*index_id)
                        .or_insert_with(|| index.clone());
                }
            } else {
                self.cache.put(profile);
            }
        }
    }

    /// 从指定物理表缓存中删除给定列/索引统计项。
    pub fn remove_stats_items(
        &mut self,
        physical_ids: &[i64],
        column_ids: &HashSet<i64>,
        index_ids: &HashSet<i64>,
    ) {
        for physical_id in physical_ids {
            if let Some(stats) = self.cache.tables.get_mut(physical_id) {
                stats.columns.retain(|id, _| !column_ids.contains(id));
                stats.indexes.retain(|id, _| !index_ids.contains(id));
            }
        }
    }

    /// 将 DDL 事件入队，供统计侧异步处理。
    pub fn enqueue_ddl_event(&mut self, event: String) {
        self.ddl_events.push_back(event);
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.ddl_events.clear();
        self.backend.reset_session_stats_list();
        self.reset_system_database_id_cache();
    }

    /// 清空系统库 ID 缓存。
    pub fn reset_system_database_id_cache(&mut self) {
        self.table_stats.system_database_ids.clear();
    }

    /// 测试用：返回系统库 ID 缓存大小。
    pub fn system_database_id_cache_len_for_test(&self) -> usize {
        self.table_stats.system_database_ids.len()
    }

    /// 取物理表统计；缺失时按表信息生成（并可能缓存）伪统计。
    pub fn physical_table_stats(&mut self, physical_id: i64, table: &TableInfo) -> TableStats {
        self.table_stats
            .stats_by_physical_id(&mut self.cache, &mut self.backend, physical_id, Some(table))
            .expect("table info always produces pseudo statistics")
    }

    /// 只读取缓存，允许返回已缓存的伪统计，不为缺失项创建伪统计。
    pub fn non_pseudo_physical_table_stats(&self, physical_id: i64) -> Option<&TableStats> {
        self.cache.get(physical_id)
    }

    /// 强制刷盘统计增量；失败时仅告警不向上返回。
    pub fn flush_stats(&mut self) {
        if let Err(error) = self.dump_stats_delta_to_kv(true) {
            self.backend.warn_flush_error(&error);
        }
    }

    /// Flushes the local statistics delta collector before ANALYZE. Unlike the
    /// background flush wrapper, this boundary preserves the backend error so
    /// statement execution can stop before building or publishing statistics.
    /// ANALYZE 前强制刷增量，错误向上传播以中止语句。
    pub fn preflush_stats_delta(&mut self) -> Result<(), Error> {
        self.dump_stats_delta_to_kv(true)
    }

    /// 启动用量统计相关后台 worker。
    pub fn start_worker(&mut self) {
        self.backend.start_usage_worker();
    }

    pub fn close(&mut self) {
        self.backend.close_pool();
        self.cache.close();
        self.backend.close_usage();
        self.backend.close_auto_analyze();
        self.reset_system_database_id_cache();
    }

    /// 用给定缓存整体替换当前缓存（内部测试/初始化用）。
    pub(crate) fn replace_cache(&mut self, cache: StatsCache) {
        self.cache = cache;
    }
}

/// 将 Handle 适配为 ANALYZE 存储接口，供会话/执行器提交统计。
impl<B: HandleBackend> AnalyzeStatsStorage for Handle<B> {
    /// 注册一张新的物理表统计槽位（ID 必须为正且尚未存在）。
    fn register_table_stats(&mut self, table_id: i64) -> Result<(), Error> {
        if table_id <= 0 {
            return Err(Error("statistics table ID must be positive".to_owned()));
        }
        if self.cache.get(table_id).is_some() {
            return Err(Error(format!("statistics table {table_id} already exists")));
        }
        self.cache.put(TableStats {
            physical_id: table_id,
            pseudo: false,
            initialized: true,
            ..TableStats::default()
        });
        Ok(())
    }

    /// 记录 DML 引起的行增量与修改行数。
    fn record_table_mutation(
        &mut self,
        table_id: i64,
        row_delta: i64,
        modified_rows: i64,
    ) -> Result<(), Error> {
        if modified_rows < 0 {
            return Err(Error("modified row count must not be negative".to_owned()));
        }
        let table = self
            .cache
            .get_mut(table_id)
            .ok_or_else(|| Error(format!("unknown statistics table {table_id}")))?;
        table.realtime_count = table.realtime_count.saturating_add(row_delta).max(0);
        table.modify_count = table.modify_count.saturating_add(modified_rows);
        Ok(())
    }

    /// 兼容入口：分配版本并发布该表的 ANALYZE 结果。
    fn analyze_table_stats(&mut self, table_id: i64) -> Result<u64, Error> {
        // This compatibility entry point shares the exact atomic Handle commit
        // used by SQL ANALYZE. Session/executor code remains responsible for
        // kill checks and job orchestration before calling the commit boundary.
        let mut profile = self
            .cache
            .get(table_id)
            .cloned()
            .ok_or_else(|| Error(format!("unknown statistics table {table_id}")))?;
        let version = self.allocate_stats_version();
        profile.modify_count = 0;
        profile.analyze_count = profile.realtime_count;
        self.publish_runtime_stats(version, vec![profile], Vec::new())
            .map_err(|error| Error(error.to_string()))?;
        Ok(version)
    }
}

#[derive(Default)]
struct TableStatsGetter {
    system_database_ids: HashSet<i64>,
}

impl TableStatsGetter {
    /// 按物理 ID 取统计；未命中则构造伪统计并按分区/临时表/系统库规则决定是否入缓存。
    fn stats_by_physical_id(
        &mut self,
        cache: &mut StatsCache,
        backend: &mut impl HandleBackend,
        physical_id: i64,
        info: Option<&TableInfo>,
    ) -> Option<TableStats> {
        if let Some(table) = cache.get(physical_id) {
            return Some(table.clone());
        }
        let info = info?;
        let pseudo = TableStats::pseudo(physical_id);
        // 分区表伪统计受数量上限约束；临时表不写入缓存。
        let should_cache = !info.partitioned || cache.len() < PSEUDO_PARTITION_CACHE_LIMIT;
        if !should_cache || info.temporary != TemporaryTableType::None {
            return Some(pseudo);
        }
        match self.is_system_table(backend, physical_id, info) {
            Ok(true) | Err(_) => Some(pseudo),
            Ok(false) => {
                cache.put(pseudo.clone());
                Some(pseudo)
            }
        }
    }

    /// 判定是否系统库表，命中后缓存 database_id 以免重复查询。
    fn is_system_table(
        &mut self,
        backend: &mut impl HandleBackend,
        physical_id: i64,
        info: &TableInfo,
    ) -> Result<bool, Error> {
        if info.database_id <= 0 {
            return Err(Error(format!(
                "invalid database ID {} for table {physical_id}",
                info.database_id
            )));
        }
        if backend.memory_schema_id(info.database_id)
            || self.system_database_ids.contains(&info.database_id)
        {
            return Ok(true);
        }
        let system = backend.system_schema(info.database_id)?;
        if system {
            self.system_database_ids.insert(info.database_id);
        }
        Ok(system)
    }
}

pub struct AnalyzeHandle<'a> {
    cache: &'a mut StatsCache,
    next_stats_version: &'a mut u64,
    analyze_jobs: &'a mut Vec<RuntimeAnalyzeJob>,
}

impl AnalyzeHandle<'_> {
    /// 分配下一个单调递增的统计版本号。
    pub fn allocate_stats_version(&mut self) -> u64 {
        *self.next_stats_version = self.next_stats_version.saturating_add(1);
        *self.next_stats_version
    }

    /// 发布 ANALYZE 结果到缓存。
    pub fn publish_runtime_stats(
        &mut self,
        version: u64,
        profiles: Vec<TableStats>,
        jobs: Vec<RuntimeAnalyzeJob>,
    ) -> Result<(), Error> {
        // 同一批内物理表 ID 不得重复，且必须已在缓存中注册。
        let mut physical_ids = HashSet::new();
        for profile in &profiles {
            if !physical_ids.insert(profile.physical_id) {
                return Err(Error(format!(
                    "duplicate statistics table {} in analyze batch",
                    profile.physical_id
                )));
            }
            if self.cache.get(profile.physical_id).is_none() {
                return Err(Error(format!(
                    "unknown statistics table {}",
                    profile.physical_id
                )));
            }
        }
        // 若携带 ANALYZE 作业，则作业覆盖的物理表集合须与 profiles 完全一致。
        if !jobs.is_empty() {
            let mut job_physical_ids = HashSet::new();
            for job in &jobs {
                if job.physical_ids.is_empty() {
                    return Err(Error(format!(
                        "analyze job for {}.{} has no physical table IDs",
                        job.database, job.table
                    )));
                }
                for physical_id in &job.physical_ids {
                    if !physical_ids.contains(physical_id) {
                        return Err(Error(format!(
                            "analyze job for {}.{} references unknown batch table {}",
                            job.database, job.table, physical_id
                        )));
                    }
                    // Go records separate global-merge jobs for columns and
                    // indexes, so multiple jobs may legitimately cover the
                    // same physical table in one analyze batch.
                    job_physical_ids.insert(*physical_id);
                }
            }
            if job_physical_ids != physical_ids {
                return Err(Error(
                    "analyze jobs do not cover every statistics table in the batch".to_owned(),
                ));
            }
        }
        // 先在副本上组装，成功后再替换，保证提交原子性。
        let mut next_cache = self.cache.clone();
        for mut profile in profiles {
            profile.version = version;
            profile.last_analyze_version = version;
            profile.last_stats_hist_version = version;
            profile.modify_count = 0;
            // ANALYZE 成功后以当前行数作为后续自动分析比例的分母。
            profile.analyze_count = profile.realtime_count;
            profile.pseudo = false;
            next_cache.put(profile);
        }
        *self.cache = next_cache;
        *self.next_stats_version = (*self.next_stats_version).max(version);
        self.record_analyze_jobs(jobs);
        Ok(())
    }

    /// 追加 ANALYZE 作业记录。
    pub fn record_analyze_jobs(&mut self, jobs: Vec<RuntimeAnalyzeJob>) {
        for job in jobs {
            self.analyze_jobs.retain(|existing| {
                existing.database != job.database
                    || existing.table != job.table
                    || existing.partition != job.partition
                    || existing.state != "running"
            });
            self.analyze_jobs.push(job);
        }
    }
}
