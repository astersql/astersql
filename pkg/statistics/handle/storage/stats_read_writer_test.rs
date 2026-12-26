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

// `stats_read_writer` / JSON 转换相关单元测试。
//
// 校验遗留 JSON 统计中带数据的列会被提升为 stats_version=1。

#[test]
/// 含 NDV 的遗留 JSON 列在转为 TableStats 时应得到 stats_version=1。
fn canonical_legacy_json_stats_promote_data_bearing_columns_to_version_one() {
    let mut json = crate::JsonTable::default();
    json.stats.columns.insert(
        "a".to_owned(),
        crate::ColumnStats {
            histogram: crate::Histogram {
                ndv: 3,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let table = crate::table_stats_from_json(8, &json);
    assert_eq!(table.physical_id, 8);
    assert_eq!(table.columns["a"].stats_version, 1);
}

struct MetaOnlyStore;

impl crate::SqlStore for MetaOnlyStore {
    fn start_ts(&self) -> Result<u64, crate::Error> {
        Ok(100)
    }

    fn execute(&self, sql: &str) -> Result<Vec<crate::Row>, crate::Error> {
        if sql.starts_with("select version,modify_count,count") {
            return Ok(vec![crate::Row(vec![
                crate::Value::UInt(10),
                crate::Value::Int(2),
                crate::Value::Int(3),
            ])]);
        }
        Ok(Vec::new())
    }
}

struct RecordingStore {
    statements: std::sync::Mutex<Vec<String>>,
}

impl RecordingStore {
    fn new() -> Self {
        Self {
            statements: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl crate::SqlStore for RecordingStore {
    fn start_ts(&self) -> Result<u64, crate::Error> {
        Ok(321)
    }

    fn execute(&self, sql: &str) -> Result<Vec<crate::Row>, crate::Error> {
        self.statements
            .lock()
            .expect("recording store mutex poisoned")
            .push(sql.to_owned());
        Ok(Vec::new())
    }
}

/// Commit 249288e shares the exact slow-write predicate between ANALYZE and
/// delta dumping, then refreshes only `stats_meta.version` for a slow dump.
#[test]
fn test_is_stats_meta_write_too_slow_commit_249288e() {
    use std::time::Duration;

    assert!(!crate::is_stats_meta_write_too_slow(
        Duration::ZERO,
        Duration::from_secs(60)
    ));
    assert!(!crate::is_stats_meta_write_too_slow(
        Duration::from_millis(100),
        Duration::from_millis(499)
    ));
    assert!(crate::is_stats_meta_write_too_slow(
        Duration::from_millis(100),
        Duration::from_millis(500)
    ));

    let store = RecordingStore::new();
    let version = crate::update_stats_meta_version(&store, &[7, 9]).unwrap();
    assert_eq!(version, 321);
    let statements = store.statements.lock().unwrap();
    assert_eq!(
        statements.as_slice(),
        &["update mysql.stats_meta set version = 321 where table_id in (7,9)"]
    );
    assert!(!statements[0].contains("last_stats_histograms_version"));
}

/// ANALYZE persists the histogram row, removes stale sketches, and records
/// the column analyze time just like the Go storage path.
#[test]
fn analyze_save_updates_histogram_auxiliary_rows() {
    let store = RecordingStore::new();
    let results = crate::AnalyzeResults {
        table_id: 7,
        snapshot: 12,
        count: 20,
        stats_version: 2,
        columns: vec![(
            false,
            crate::ColumnStats {
                histogram: crate::Histogram {
                    id: 3,
                    ndv: 4,
                    null_count: 1,
                    correlation: 0.25,
                    ..Default::default()
                },
                fm_sketch: Some(vec![0xab, 0xcd]),
                stats_version: 2,
                ..Default::default()
            },
        )],
        ..Default::default()
    };

    crate::save_analyze_result_to_storage(&store, &results, false).unwrap();
    let statements = store
        .statements
        .lock()
        .expect("recording store mutex poisoned")
        .clone();
    assert!(statements.iter().any(|sql| {
        sql.starts_with("replace into mysql.stats_histograms")
            && sql.contains("321")
            && sql.contains(",4,321,1,")
    }));
    assert!(statements.iter().any(|sql| {
        sql == "delete from mysql.stats_fm_sketch where table_id=7 and is_index=0 and hist_id=3"
    }));
    assert!(statements.iter().any(|sql| {
        sql.starts_with("insert into mysql.stats_fm_sketch") && sql.contains("x'abcd'")
    }));
    assert!(statements.iter().any(|sql| {
        sql.starts_with("insert into mysql.column_stats_usage") && sql.contains("last_analyzed_at")
    }));
}

/// Commit f01fb0a keeps add-column statistics in the same lock order as
/// ANALYZE: lock `stats_meta` before mutating any histogram rows.
#[test]
#[allow(non_snake_case)]
fn TestInsertColStats2KVDoesNotDeadlockWithAnalyzeSave() {
    let store = RecordingStore::new();
    let column = crate::ColumnStats {
        histogram: crate::Histogram {
            id: 100,
            ..Default::default()
        },
        stats_version: 2,
        ..Default::default()
    };

    crate::insert_column_stats_to_kv(&store, 7, &column).unwrap();

    let statements = store
        .statements
        .lock()
        .expect("recording store mutex poisoned");
    assert_eq!(
        statements.first().map(String::as_str),
        Some("select count from mysql.stats_meta where table_id=7 for update")
    );
    let histogram_write = statements
        .iter()
        .position(|sql| sql.contains("mysql.stats_histograms"))
        .expect("add-column statistics must write a histogram row");
    assert!(histogram_write > 0);
}

/// A complete storage load replaces the histogram maps; removed DDL objects
/// must not survive through the optional cache baseline.
#[test]
fn table_stats_load_drops_histograms_missing_from_storage() {
    let mut existing = crate::TableStats {
        physical_id: 9,
        ..Default::default()
    };
    existing.columns.insert(
        "dropped".to_owned(),
        crate::ColumnStats {
            histogram: crate::Histogram {
                id: 4,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let loaded = crate::table_stats_from_storage(&MetaOnlyStore, 9, 0, Some(existing)).unwrap();
    assert!(loaded.columns.is_empty());
    assert!(loaded.indices.is_empty());
    assert_eq!(loaded.count, 3);
    assert_eq!(loaded.modify_count, 2);
}

struct SlowUpdateFailureStore {
    start_ts_calls: std::sync::atomic::AtomicUsize,
}

impl crate::SqlStore for SlowUpdateFailureStore {
    fn start_ts(&self) -> Result<u64, crate::Error> {
        if self
            .start_ts_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            Ok(100)
        } else {
            Err(crate::Error(
                "mock update stats meta version failed".to_owned(),
            ))
        }
    }

    fn execute(&self, _sql: &str) -> Result<Vec<crate::Row>, crate::Error> {
        Ok(Vec::new())
    }
}

#[test]
fn slow_analyze_version_refresh_uses_canonical_error() {
    let store = std::sync::Arc::new(SlowUpdateFailureStore {
        start_ts_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let writer = crate::new_stats_read_writer(
        store,
        astersql_statistics_handle_util::new_lease_getter(std::time::Duration::from_nanos(2)),
        Default::default(),
    );

    let error = writer
        .save_analyze_result(
            &crate::AnalyzeResults {
                table_id: 7,
                snapshot: 12,
                count: 20,
                stats_version: 2,
                ..Default::default()
            },
            false,
        )
        .unwrap_err();

    assert_eq!(
        error.0,
        "failed to update stats meta version while saving statistics; the system may be too busy; please retry the operation later: mock update stats meta version failed"
    );
}

#[test]
fn update_stats_meta_version_for_gc_writes_only_current_meta() {
    let store = std::sync::Arc::new(RecordingStore::new());
    let writer = crate::new_stats_read_writer(
        store.clone(),
        astersql_statistics_handle_util::new_lease_getter(std::time::Duration::ZERO),
        Default::default(),
    );
    writer.update_stats_meta_version_for_gc(7).unwrap();
    assert_eq!(
        store.statements.lock().unwrap().as_slice(),
        [
            "update mysql.stats_meta set version = 321, last_stats_histograms_version = 321 where table_id in (7)"
        ]
    );
}

#[test]
fn read_writer_uses_the_callers_live_cache_baseline() {
    use std::sync::Arc;
    let cache = Arc::new(crate::TableStatsCache::default());
    let writer = crate::new_stats_read_writer(
        Arc::new(RecordingStore::new()),
        astersql_statistics_handle_util::new_lease_getter(std::time::Duration::ZERO),
        cache.clone(),
    );
    for count in [7, 19] {
        cache.lock().unwrap().insert(
            4,
            crate::TableStats {
                physical_id: 4,
                count,
                ..Default::default()
            },
        );
        assert_eq!(writer.table_stats_from_storage(4, 0).unwrap().count, count);
    }
    assert_eq!(
        writer.table_stats_from_storage(5, 0).unwrap().physical_id,
        5
    );
    assert!(!cache.lock().unwrap().contains_key(&5));
}
