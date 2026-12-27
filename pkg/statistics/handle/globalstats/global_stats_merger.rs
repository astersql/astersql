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

use crate::{
    GlobalStats, Histogram, MAX_PARTITION_MERGE_BATCH_SIZE, MergeOptions, PartitionItemStats,
    PartitionStats, PartitionStatsProvider, merge_global_top_n_by_concurrency,
    merge_partition_top_n,
};
use astersql_statistics::{PartitionNDVMerger, UniqueByLocalIndex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};

fn unique_global_ndv(items: &[PartitionItemStats], count: i64) -> i64 {
    items
        .iter()
        .map(|item| item.histogram.ndv)
        .sum::<i64>()
        .min(count)
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::Acquire) {
        Err("query interrupted".into())
    } else {
        Ok(())
    }
}

fn missing_item_error(partition: &PartitionStats, index: usize, column_stats: bool) -> String {
    let kind = if column_stats {
        "partition column stats missing"
    } else {
        "partition stats missing"
    };
    format!("{kind}: partition `{}` item {index}", partition.name)
}

pub(super) struct GlobalStatsMerger<'a> {
    pub provider: &'a dyn PartitionStatsProvider,
    pub table_id: i64,
    pub item_count: usize,
}

enum MergeInput {
    Meta(GlobalStats),
    Item(usize, Vec<PartitionItemStats>),
}

impl GlobalStatsMerger<'_> {
    pub(super) fn merge(
        self,
        options: MergeOptions,
        cancelled: &AtomicBool,
    ) -> Result<GlobalStats, String> {
        check_cancelled(cancelled)?;
        let skip_missing = options.skip_missing;
        std::thread::scope(|scope| {
            // Hand off one column or index at a time. Dropping the receiver on
            // error also releases the loader if it is waiting on the next send.
            let (tx, rx) = sync_channel(0);
            let loader = scope.spawn(move || self.load(skip_missing, cancelled, tx));
            let mut output = GlobalStats::default();
            let merged = rx.into_iter().try_for_each(|input| {
                check_cancelled(cancelled)?;
                match input {
                    MergeInput::Meta(meta) => output = meta,
                    MergeInput::Item(index, items) => {
                        merge_item(&mut output, index, items, &options, cancelled)?;
                    }
                }
                Ok::<_, String>(())
            });
            let loaded = loader
                .join()
                .map_err(|_| "global stats loader panicked".to_owned())?;
            loaded?;
            merged?;
            Ok(output)
        })
    }

    fn load(
        self,
        skip_missing: bool,
        cancelled: &AtomicBool,
        tx: SyncSender<MergeInput>,
    ) -> Result<(), String> {
        let mut partitions = self.provider.partitions(self.table_id)?;
        let item_count = self.item_count;
        let mut output = GlobalStats {
            histograms: vec![None; item_count],
            top_ns: vec![None; item_count],
            fm_sketches: vec![None; item_count],
            ..GlobalStats::default()
        };
        for partition in &mut partitions {
            check_cancelled(cancelled)?;
            output.count += partition.count;
            output.modify_count += partition.modify_count;
            for index in 0..item_count {
                let item = partition.items.get(index).and_then(Option::as_ref);
                let mut skip_partition = false;
                if !item.is_some_and(|item| item.analyzed) {
                    let missing = missing_item_error(partition, index, false);
                    if !skip_missing {
                        return Err(missing);
                    }
                    output.missing_partition_stats.push(missing);
                    skip_partition = true;
                }
                // Go evaluates this independently from the analyzed check, so an
                // unanalyzed row-bearing item can produce both diagnostics.
                let column_stats_missing = partition.count > 0
                    && item.is_none_or(|item| {
                        item.histogram.buckets.is_empty() && item.top_n.total_count() == 0
                    });
                if column_stats_missing {
                    let missing = missing_item_error(partition, index, true);
                    if !skip_missing {
                        return Err(missing);
                    }
                    output.missing_partition_stats.push(missing);
                    skip_partition = true;
                }
                if skip_partition && let Some(slot) = partition.items.get_mut(index) {
                    *slot = None;
                }
            }
        }
        if tx.send(MergeInput::Meta(output)).is_err() {
            return Ok(());
        }
        for index in 0..item_count {
            check_cancelled(cancelled)?;
            let items: Vec<_> = partitions
                .iter_mut()
                .filter_map(|partition| partition.items.get_mut(index)?.take())
                .collect();
            if !items.is_empty() && tx.send(MergeInput::Item(index, items)).is_err() {
                break;
            }
        }
        Ok(())
    }
}

fn merge_item(
    output: &mut GlobalStats,
    index: usize,
    items: Vec<PartitionItemStats>,
    options: &MergeOptions,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    // 先合并 FMSketch。
    let mut fms = items[0].fm_sketch.clone();
    for item in items.iter().skip(1) {
        fms.merge(&item.fm_sketch);
    }
    let mut ndv_merger = PartitionNDVMerger::default();
    let has_complete_sketches = items.iter().all(|item| item.fm_sketch.detailed.is_some());
    if has_complete_sketches {
        for item in &items {
            ndv_merger.Merge(item.fm_sketch.detailed.as_ref().unwrap().clone());
        }
    }
    let mut histograms = items
        .iter()
        .map(|item| item.histogram.clone())
        .collect::<Vec<_>>();
    let top_ns = items
        .iter()
        .map(|item| item.top_n.clone())
        .collect::<Vec<_>>();
    // 统计版本 1 或并发度 < 2 走串行 TopN 合并，否则按并发批次合并。
    let (top, popped) = if options.concurrency < 2 || options.version == 1 {
        merge_partition_top_n(
            &top_ns,
            options.top_n_size,
            &mut histograms,
            options.version,
            cancelled,
        )?
    } else {
        let batch = (top_ns.len() / options.concurrency).clamp(1, MAX_PARTITION_MERGE_BATCH_SIZE);
        merge_global_top_n_by_concurrency(
            &top_ns,
            options.top_n_size,
            &mut histograms,
            options.version,
            options.concurrency,
            batch,
            cancelled,
        )?
    };
    let local_unique = options
        .schema
        .as_ref()
        .zip(options.items.get(index))
        .is_some_and(|(schema, item)| UniqueByLocalIndex(schema, item.is_index, item.id));
    let mut ndv = if local_unique {
        unique_global_ndv(&items, output.count)
    } else if has_complete_sketches {
        ndv_merger.NDV().min(output.count)
    } else {
        fms.ndv.min(output.count)
    };
    if has_complete_sketches && ndv_merger.Sampled() && !local_unique {
        let observed_not_null = items
            .iter()
            .map(|item| {
                let histogram_rows = item
                    .histogram
                    .buckets
                    .last()
                    .map_or(0, |bucket| bucket.count);
                let top_n_rows = item.top_n.total_count() as i64;
                if histogram_rows + top_n_rows == 0 {
                    item.fm_sketch
                        .detailed
                        .as_ref()
                        .map_or(0, |sketch| sketch.NotNullRows())
                } else {
                    histogram_rows + top_n_rows
                }
            })
            .sum::<i64>();
        ndv = ndv.min(observed_not_null).min(output.count);
    }
    let mut merged = Histogram {
        id: histograms[0].id,
        // NDV 不超过全局行数。
        ndv,
        ..Histogram::default()
    };
    for histogram in histograms {
        merged.buckets.extend(histogram.buckets);
        for (key, value) in histogram.exact_counts {
            *merged.exact_counts.entry(key).or_default() += value;
        }
    }
    // TopN 溢出值写回直方图 exact_counts。
    for value in popped {
        *merged.exact_counts.entry(value.encoded).or_default() += value.count as f64;
    }
    // Histogram buckets are ordered by their value bounds in Go.  This
    // model does not carry bounds, so retain the source order rather than
    // sorting by row count (which changes the histogram's meaning).
    if merged.buckets.len() > options.bucket_count && options.bucket_count > 0 {
        merged.buckets.truncate(options.bucket_count);
    }
    for bucket in &mut merged.buckets {
        bucket.ndv = 0;
    }
    output.histograms[index] = Some(merged);
    output.top_ns[index] = top;
    // 合并后 FMSketch 不再保留（NDV 已写入直方图）。
    output.fm_sketches[index] = None;
    Ok(())
}
