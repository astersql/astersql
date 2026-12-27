// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

// 分区表全局统计合并。
//
// 将各分区的直方图（Histogram）、TopN、FMSketch 合并为全局统计
// （global stats），供优化器在动态裁剪（dynamic prune）模式下估计整表基数。
use crate::global_stats_merger::GlobalStatsMerger;
use crate::{FmSketch, Histogram, TopN};
use astersql_meta_model::TableInfo;
use std::sync::atomic::AtomicBool;

/// 并发合并 TopN 时每个 worker 批次大小上限。
pub const MAX_PARTITION_MERGE_BATCH_SIZE: usize = 256;

/// 单个分区的统计快照：行数、修改计数与各列/索引项。
#[derive(Clone, Debug, Default)]
pub struct PartitionStats {
    /// 分区名（用于缺失诊断文案）。
    pub name: String,
    /// 分区行数。
    pub count: i64,
    /// 自上次 ANALYZE 以来的修改行数估计。
    pub modify_count: i64,
    /// 按列/索引下标对齐的项统计；`None` 表示该项缺失。
    pub items: Vec<Option<PartitionItemStats>>,
}

/// 分区内某一列或索引的统计组件集合。
#[derive(Clone, Debug, Default)]
pub struct PartitionItemStats {
    /// 等深直方图。
    pub histogram: Histogram,
    /// 高频值 TopN。
    pub top_n: TopN,
    /// FMSketch，用于 NDV（不同值个数）估计。
    pub fm_sketch: FmSketch,
    /// 该项是否已完成 ANALYZE。
    pub analyzed: bool,
}

/// 合并后的全局统计：按项下标对齐的各组件，以及缺失分区列表与汇总行数。
#[derive(Clone, Debug, Default)]
pub struct GlobalStats {
    pub histograms: Vec<Option<Histogram>>,
    pub top_ns: Vec<Option<TopN>>,
    pub fm_sketches: Vec<Option<FmSketch>>,
    /// 在 `skip_missing` 模式下记录的缺失分区项描述。
    pub missing_partition_stats: Vec<String>,
    pub count: i64,
    pub modify_count: i64,
}

/// 合并参数：TopN 大小、桶数、统计版本、并发度与是否跳过缺失分区。
#[derive(Clone, Debug)]
pub struct MergeOptions {
    pub top_n_size: usize,
    pub bucket_count: usize,
    pub version: i64,
    pub concurrency: usize,
    pub skip_missing: bool,
    /// Schema metadata and item identities used to recognize local uniqueness.
    pub schema: Option<TableInfo>,
    pub items: Vec<GlobalStatsItem>,
}

#[derive(Clone, Copy, Debug)]
pub struct GlobalStatsItem {
    pub id: i64,
    pub is_index: bool,
}

/// 按表 ID 提供各分区统计的数据源。
pub trait PartitionStatsProvider: Sync {
    fn partitions(&self, table_id: i64) -> Result<Vec<PartitionStats>, String>;
}

/// 将合并结果按项写回存储的接口。
pub trait GlobalStatsWriter {
    fn save(&self, table_id: i64, item_index: usize, stats: &GlobalStats) -> Result<(), String>;
}

/// 由加载线程逐项交给合并器，等待合并完成后返回全局统计。
pub fn merge_partition_stats_to_global(
    provider: &dyn PartitionStatsProvider,
    table_id: i64,
    item_count: usize,
    options: MergeOptions,
    cancelled: &AtomicBool,
) -> Result<GlobalStats, String> {
    GlobalStatsMerger {
        provider,
        table_id,
        item_count,
    }
    .merge(options, cancelled)
}

/// 将全局统计按有直方图的项逐个写回；保留最后一次写失败错误。
pub fn write_global_stats(
    writer: &dyn GlobalStatsWriter,
    table_id: i64,
    stats: &GlobalStats,
) -> Result<(), String> {
    let mut last = None;
    for index in 0..stats.histograms.len() {
        if stats.histograms[index].is_none() {
            continue;
        }
        if let Err(error) = writer.save(table_id, index, stats) {
            last = Some(error);
        }
    }
    last.map_or(Ok(()), Err)
}
