// Copyright 2026 AsterSQL.

use crate::{
    MergeOptions, PartitionStats, PartitionStatsProvider, merge_partition_stats_to_global,
};
use std::sync::atomic::AtomicBool;

struct EmptyItemProvider;

impl PartitionStatsProvider for EmptyItemProvider {
    fn partitions(&self, table_id: i64) -> Result<Vec<PartitionStats>, String> {
        assert_eq!(table_id, 42);
        Ok(vec![PartitionStats {
            name: "p0".into(),
            count: 3,
            modify_count: 1,
            items: Vec::new(),
        }])
    }
}

#[test]
fn async_merge_allows_an_empty_resolved_histogram_list() {
    let provider = EmptyItemProvider;
    let options = MergeOptions {
        top_n_size: 0,
        bucket_count: 0,
        version: 2,
        concurrency: 1,
        skip_missing: false,
        schema: None,
        items: Vec::new(),
    };

    let result =
        merge_partition_stats_to_global(&provider, 42, 0, options, &AtomicBool::new(false))
            .unwrap();
    assert_eq!(result.count, 3);
    assert_eq!(result.modify_count, 1);
    assert!(result.histograms.is_empty());
    assert!(result.missing_partition_stats.is_empty());
}

#[test]
fn loader_runs_off_the_caller_and_propagates_storage_errors() {
    struct FailingProvider(std::thread::ThreadId);
    impl PartitionStatsProvider for FailingProvider {
        fn partitions(&self, _: i64) -> Result<Vec<PartitionStats>, String> {
            assert_ne!(self.0, std::thread::current().id());
            Err("partition read failed".into())
        }
    }

    let options = MergeOptions {
        top_n_size: 1,
        bucket_count: 2,
        version: 2,
        concurrency: 1,
        skip_missing: false,
        schema: None,
        items: Vec::new(),
    };
    let provider = FailingProvider(std::thread::current().id());
    let error = merge_partition_stats_to_global(&provider, 42, 1, options, &AtomicBool::new(false))
        .unwrap_err();
    assert_eq!(error, "partition read failed");
}
