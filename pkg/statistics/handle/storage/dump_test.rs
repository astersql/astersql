// Copyright 2026 AsterSQL.
// Copyright 2018 PingCAP, Inc.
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

use std::collections::HashMap;
use std::sync::Mutex;

use crate::{
    Bucket, ColumnStats, Error, Histogram, JsonTable, PredicateColumn, TableStats, TopNItem,
    generate_json_table_from_stats, table_stats_from_json,
};

fn column(name: &str, id: i64, stats_version: i64) -> ColumnStats {
    ColumnStats {
        name: name.to_owned(),
        histogram: Histogram {
            id,
            ndv: 3,
            null_count: 1,
            last_update_version: 101,
            total_column_size: 24,
            correlation: 0.75,
            buckets: vec![Bucket {
                count: 4,
                repeat: 2,
                lower: vec![0, 1],
                upper: vec![2, 3],
                ndv: 2,
            }],
        },
        cmsketch: Some(vec![4, 5]),
        top_n: vec![TopNItem {
            encoded: vec![6, 7],
            count: 8,
        }],
        fm_sketch: Some(vec![9, 10]),
        stats_version,
    }
}

fn complete_json_table() -> JsonTable {
    JsonTable {
        database_name: "test".to_owned(),
        table_name: "t".to_owned(),
        stats: TableStats {
            physical_id: 42,
            count: 7,
            modify_count: 2,
            version: 99,
            stats_version: 2,
            columns: HashMap::from([("a".to_owned(), column("a", 1, 2))]),
            indices: HashMap::from([("idx".to_owned(), column("idx", 2, 2))]),
        },
        predicate_columns: vec![
            PredicateColumn {
                id: 1,
                last_used_at: None,
                last_analyzed_at: Some("2026-01-02 03:04:05".to_owned()),
            },
            PredicateColumn {
                id: 2,
                last_used_at: Some("2026-01-01 01:02:03".to_owned()),
                last_analyzed_at: Some("2026-01-02 03:04:05".to_owned()),
            },
        ],
        is_historical_stats: true,
    }
}

#[derive(Default)]
struct DumpLoadStore {
    statements: Mutex<Vec<String>>,
}

impl DumpLoadStore {
    fn statements(&self) -> Vec<String> {
        self.statements.lock().unwrap().clone()
    }
}

impl crate::SqlStore for DumpLoadStore {
    fn start_ts(&self) -> Result<u64, crate::Error> {
        Ok(123)
    }

    fn execute(&self, sql: &str) -> Result<Vec<crate::Row>, crate::Error> {
        self.statements.lock().unwrap().push(sql.to_owned());
        Ok(Vec::new())
    }
}

#[test]
fn fm_sketch_dump_load_persists_columns_and_indices() {
    let loaded = table_stats_from_json(42, &complete_json_table());
    let store = DumpLoadStore::default();

    crate::save_column_or_index_stats(&store, 42, false, &loaded.columns["a"]).unwrap();
    crate::save_column_or_index_stats(&store, 42, true, &loaded.indices["idx"]).unwrap();

    let statements = store.statements();
    for is_index in [0, 1] {
        let fm_insert = statements
            .iter()
            .position(|sql| {
                sql == &format!(
                    "insert into mysql.stats_fm_sketch (table_id,is_index,hist_id,value) values (42,{is_index},{},x'090a')",
                    is_index + 1
                )
            })
            .expect("dump/load must restore the FM sketch for both columns and indices");
        let histogram_replace = statements
            .iter()
            .position(|sql| {
                sql.starts_with("replace into mysql.stats_histograms")
                    && sql.contains(&format!("(42,{is_index},{},", is_index + 1))
            })
            .expect("dump/load must restore the matching histogram");
        assert!(
            fm_insert < histogram_replace,
            "the FM sketch must be committed with the histogram before a concurrent ANALYZE can run"
        );
    }
}

#[test]
fn test_load_stats_fm_sketch_concurrent_analyze() {
    // Interleave a second save at the histogram write. The original load
    // must not overwrite the newer sketch after this point.
    struct InterleavedStore {
        writes: DumpLoadStore,
        is_index: bool,
        analyzed: ColumnStats,
    }

    impl crate::SqlStore for InterleavedStore {
        fn start_ts(&self) -> Result<u64, Error> {
            Ok(122)
        }

        fn execute(&self, sql: &str) -> Result<Vec<crate::Row>, Error> {
            let result = self.writes.execute(sql)?;
            if sql.starts_with("replace into mysql.stats_histograms") {
                crate::save_column_or_index_stats(&self.writes, 42, self.is_index, &self.analyzed)?;
            }
            Ok(result)
        }
    }

    fn sketch(hashes: &[u64]) -> Vec<u8> {
        let n = hashes.len() as i64;
        let fm = astersql_statistics::NewSampledFMSketchFromHashes(hashes, &[], n, n, 0);
        astersql_statistics::EncodeFMSketch(Some(&fm)).unwrap()
    }

    for is_index in [false, true] {
        let mut json = complete_json_table();
        let stats = if is_index {
            json.stats.indices.get_mut("idx").unwrap()
        } else {
            json.stats.columns.get_mut("a").unwrap()
        };
        stats.histogram.id = 1;
        stats.histogram.ndv = 2;
        stats.fm_sketch = Some(sketch(&[1, 2]));
        let loaded = table_stats_from_json(42, &json);
        let old = if is_index {
            &loaded.indices["idx"]
        } else {
            &loaded.columns["a"]
        };
        let mut analyzed = old.clone();
        analyzed.histogram.ndv = 3;
        analyzed.fm_sketch = Some(sketch(&[1, 2, 3]));
        let store = InterleavedStore {
            writes: DumpLoadStore::default(),
            is_index,
            analyzed,
        };
        crate::save_column_or_index_stats(&store, 42, is_index, old).unwrap();

        let writes = store.writes.statements();
        let hist = writes
            .iter()
            .rev()
            .find(|sql| sql.starts_with("replace into mysql.stats_histograms"))
            .unwrap();
        let fm = writes
            .iter()
            .rev()
            .find(|sql| sql.contains("mysql.stats_fm_sketch"))
            .unwrap();
        let key = format!("values (42,{},1,", i32::from(is_index));
        assert!(hist.contains(&format!("{key}3,123,")));
        let bytes = store.analyzed.fm_sketch.as_deref().unwrap();
        assert!(fm.ends_with(&format!(
            "{key}{})",
            crate::stats_read_writer::sql_bytes(bytes)
        )));
        let decoded = astersql_statistics::DecodeFMSketch(Some(bytes))
            .unwrap()
            .unwrap();
        assert_eq!(decoded.NDV(), 3);
    }
}

#[test]
fn sampled_fm_sketch_dump_load_preserves_envelope() {
    let sketch = astersql_statistics::NewSampledFMSketchFromHashes(&[1, 3], &[2], 10, 3, 3);
    let encoded = astersql_statistics::EncodeFMSketch(Some(&sketch)).unwrap();
    assert_eq!(encoded[..2], [0, 1]);

    let mut table = complete_json_table();
    table.stats.columns.get_mut("a").unwrap().fm_sketch = Some(encoded.clone());
    let loaded = table_stats_from_json(42, &table);
    let restored = loaded.columns["a"].fm_sketch.as_deref().unwrap();
    assert_eq!(restored, encoded);
    let decoded = astersql_statistics::DecodeFMSketch(Some(restored))
        .unwrap()
        .unwrap();
    assert!(decoded.Sampled());
    assert_eq!(decoded.NotNullRows(), 7);
}

#[test]
fn fm_sketch_dump_without_sketches_clears_stale_rows() {
    let mut json = complete_json_table();
    json.stats.columns.get_mut("a").unwrap().fm_sketch = None;
    json.stats.indices.get_mut("idx").unwrap().fm_sketch = None;
    let loaded = table_stats_from_json(42, &json);
    let store = DumpLoadStore::default();

    crate::save_column_or_index_stats(&store, 42, false, &loaded.columns["a"]).unwrap();
    crate::save_column_or_index_stats(&store, 42, true, &loaded.indices["idx"]).unwrap();

    let statements = store.statements();
    assert!(statements.iter().any(|sql| {
        sql == "delete from mysql.stats_fm_sketch where table_id=42 and is_index=0 and hist_id=1"
    }));
    assert!(statements.iter().any(|sql| {
        sql == "delete from mysql.stats_fm_sketch where table_id=42 and is_index=1 and hist_id=2"
    }));
    assert!(
        !statements
            .iter()
            .any(|sql| sql.starts_with("insert into mysql.stats_fm_sketch")),
        "a dump without sketches must not retain sketches from different statistics"
    );
}

#[test]
fn conversion_rebinds_physical_id_and_promotes_legacy_items() {
    let mut json = complete_json_table();
    json.stats.physical_id = 1;
    json.stats.stats_version = 0;
    json.stats.columns.get_mut("a").unwrap().stats_version = 0;
    json.stats.indices.get_mut("idx").unwrap().stats_version = 0;

    let converted = table_stats_from_json(88, &json);

    assert_eq!(converted.physical_id, 88);
    assert_eq!(converted.stats_version, 1);
    assert_eq!(converted.columns["a"].stats_version, 1);
    assert_eq!(converted.indices["idx"].stats_version, 1);
    assert_eq!(converted.count, json.stats.count);
    assert_eq!(converted.modify_count, json.stats.modify_count);
}

#[test]
fn conversion_keeps_empty_legacy_items_uninitialized() {
    let mut json = complete_json_table();
    let empty = ColumnStats {
        name: "empty".to_owned(),
        ..Default::default()
    };
    json.stats.stats_version = 0;
    json.stats.columns = HashMap::from([("empty".to_owned(), empty.clone())]);
    json.stats.indices = HashMap::from([("empty_idx".to_owned(), empty)]);

    let converted = table_stats_from_json(42, &json);

    assert_eq!(converted.stats_version, 0);
    assert_eq!(converted.columns["empty"].stats_version, 0);
    assert_eq!(converted.indices["empty_idx"].stats_version, 0);
}

#[test]
fn predicate_usage_is_sorted_and_keeps_nil_timestamps() {
    let stats = complete_json_table().stats;
    let usage = HashMap::from([
        (2, (Some("used".to_owned()), Some("analyzed".to_owned()))),
        (1, (None, Some("analyzed".to_owned()))),
    ]);
    let mut cancellation_checks = 0;

    let json = generate_json_table_from_stats("test", "t", &stats, &usage, || {
        cancellation_checks += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(
        cancellation_checks,
        stats.columns.len() + stats.indices.len()
    );
    assert_eq!(
        json.predicate_columns
            .iter()
            .map(|column| column.id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(json.predicate_columns[0].last_used_at, None);
    assert_eq!(
        json.predicate_columns[0].last_analyzed_at.as_deref(),
        Some("analyzed")
    );
    assert!(!json.is_historical_stats);
}

#[test]
fn dump_stops_at_the_first_cancellation_error() {
    let stats = complete_json_table().stats;
    let usage = HashMap::new();
    let mut cancellation_checks = 0;

    let error = generate_json_table_from_stats("test", "t", &stats, &usage, || {
        cancellation_checks += 1;
        Err(Error("cancelled".to_owned()))
    })
    .unwrap_err();

    assert_eq!(error.0, "cancelled");
    assert_eq!(cancellation_checks, 1);
}
