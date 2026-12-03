// Copyright 2026 AsterSQL.
// Copyright 2022 PingCAP, Inc.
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

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Instant;

use crate::{Binding, BindingCache, BindingTime, StatusDeleted, StatusDisabled, StatusEnabled};

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// The layout and pointer are forwarded unchanged to System. Only the current
// test thread records bytes, so concurrent libtest workers do not affect results.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation(size);
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn record_allocation(size: usize) {
    let _ = ALLOCATED.try_with(|bytes| bytes.set(bytes.get().map(|total| total + size)));
}

pub(super) fn allocated_bytes(run: impl FnOnce()) -> usize {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ALLOCATED.set(None);
        }
    }

    assert!(ALLOCATED.get().is_none());
    ALLOCATED.set(Some(0));
    let _reset = Reset;
    run();
    ALLOCATED.get().unwrap()
}

fn raw_binding(sql_digest: &str, bind_sql: &str) -> Arc<crate::Binding> {
    Arc::new(crate::Binding {
        BindSQL: bind_sql.to_owned(),
        SQLDigest: sql_digest.to_owned(),
        Status: crate::StatusEnabled.to_owned(),
        ..crate::Binding::default()
    })
}

#[test]
fn TestBindingCacheDigestSnapshot() {
    let b1 = raw_binding("b1", "SELECT * FROM db1.t1");
    let b2 = raw_binding("b2", "SELECT * FROM db2.t1");
    let digest = crate::noDBDigestFromBinding(&b1).unwrap();
    assert_eq!(digest, crate::noDBDigestFromBinding(&b2).unwrap());
    let map = crate::newDigestBiMap();
    map.Add(digest.clone(), b1.SQLDigest.clone());
    let first = map.NoDBDigest2SQLDigest(&digest).unwrap();
    map.Add(digest.clone(), b2.SQLDigest.clone());
    let both = map.NoDBDigest2SQLDigest(&digest).unwrap();
    map.Add("some-other-bucket".into(), b2.SQLDigest.clone());
    assert_eq!(
        map.SQLDigest2NoDBDigest("b2").as_deref(),
        Some(digest.as_str())
    );
    assert!(map.NoDBDigest2SQLDigest("some-other-bucket").is_none());
    let bytes = allocated_bytes(|| {
        for _ in 0..100 {
            std::hint::black_box(map.NoDBDigest2SQLDigest(&digest));
        }
    });
    assert_eq!(bytes, 0, "digest lookup must not allocate");

    let cache = crate::newBindingCache(i64::MAX);
    for binding in [&b1, &b2] {
        cache
            .SetBinding(binding.SQLDigest.clone(), Arc::clone(binding))
            .unwrap();
    }
    let mut candidates = both.iter();
    let cached1 = cache.GetBinding(candidates.next().unwrap()).unwrap();
    thread::scope(|scope| {
        scope
            .spawn(|| {
                map.Del("b1");
                cache.RemoveBinding("b1");
            })
            .join()
            .unwrap();
    });
    let cached2 = cache.GetBinding(candidates.next().unwrap()).unwrap();
    assert!(Arc::ptr_eq(&cached1, &b1));
    assert!(Arc::ptr_eq(&cached2, &b2));
    assert_eq!(first.as_slice(), ["b1"]);
    assert_eq!(both.as_slice(), ["b1", "b2"]);
    let remaining = map.NoDBDigest2SQLDigest(&digest).unwrap();
    map.Del("b2");
    assert!(map.NoDBDigest2SQLDigest(&digest).is_none());
    map.Add(digest.clone(), b2.SQLDigest.clone());
    assert_eq!(remaining.as_slice(), ["b2"]);
    assert_eq!(
        map.NoDBDigest2SQLDigest(&digest).unwrap().as_slice(),
        ["b2"]
    );
    assert_concurrent_survivor(&*map, &digest, &["b1"], "b2");

    const COUNT: usize = 10_000;
    let sql_digests: Vec<_> = (0..COUNT).map(|id| format!("binding-{id}")).collect();
    let bytes = allocated_bytes(|| {
        let map = crate::newDigestBiMap();
        for sql_digest in &sql_digests {
            map.Add(digest.clone(), sql_digest.clone());
        }
        assert_eq!(map.NoDBDigest2SQLDigest(&digest).unwrap().len(), COUNT);
    });
    assert!(
        bytes < COUNT * 1024,
        "adding {COUNT} digests allocated {bytes} bytes"
    );
}

fn assert_concurrent_survivor(
    map: &dyn crate::digestBiMap,
    bucket: &str,
    removed: &[&str],
    survivor: &str,
) {
    let start = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..1000 {
                let snapshot = map.NoDBDigest2SQLDigest(bucket).unwrap();
                assert!(snapshot.iter().any(|digest| digest == survivor));
            }
        });
        start.wait();
        for _ in 0..1000 {
            map.DelBatch(removed);
            for digest in removed {
                map.Add(bucket.into(), (*digest).into());
            }
        }
    });
}

#[test]
fn TestBindingCacheBatchDelete() {
    let map = crate::newDigestBiMap();
    for digest in ["a", "b", "c", "d"] {
        map.Add("shared".into(), digest.into());
    }
    for digest in ["e", "f"] {
        map.Add("other".into(), digest.into());
    }
    let before = map.NoDBDigest2SQLDigest("shared").unwrap();
    let before_other = map.NoDBDigest2SQLDigest("other").unwrap();
    map.DelBatch(&["b", "b", "d", "e", "missing"]);
    let remaining = map.NoDBDigest2SQLDigest("shared").unwrap();
    assert_eq!(remaining.as_slice(), ["a", "c"]);
    assert_eq!(map.NoDBDigest2SQLDigest("other").unwrap().as_slice(), ["f"]);
    assert_eq!(map.All(), ["a", "c", "f"]);
    for digest in ["b", "d", "e"] {
        assert!(map.SQLDigest2NoDBDigest(digest).is_none());
    }
    map.DelBatch(&["a", "c", "f"]);
    assert!(map.NoDBDigest2SQLDigest("shared").is_none());
    assert!(map.NoDBDigest2SQLDigest("other").is_none());
    assert!(map.All().is_empty());
    assert_eq!(before.as_slice(), ["a", "b", "c", "d"]);
    assert_eq!(before_other.as_slice(), ["e", "f"]);
    assert_eq!(remaining.as_slice(), ["a", "c"]);

    let cache = crate::newBindingCache(i64::MAX);
    for db in ["a", "b", "c"] {
        let binding = raw_binding(db, &format!("SELECT * FROM {db}.t"));
        cache.SetBinding(db.into(), binding).unwrap();
    }
    cache.RemoveBindings(&["a", "b", "a", "missing"]);
    assert!(cache.GetBinding("a").is_none());
    assert!(cache.GetBinding("b").is_none());
    let survivor = cache.GetBinding("c").unwrap();
    assert_eq!(cache.GetMemUsage(), survivor.size().ceil() as i64);
    assert_eq!(cache.Size(), 1);

    map.Add("shared".into(), "survivor".into());
    assert_concurrent_survivor(&*map, "shared", &["a", "b"], "survivor");

    const COUNT: usize = 10_000;
    let digests: Vec<_> = (0..COUNT).map(|id| format!("{id:064x}")).collect();
    let keys: Vec<_> = digests.iter().map(String::as_str).collect();
    for delete_count in [COUNT / 2, COUNT] {
        let map = seeded_map(&digests);
        let snapshot = map.NoDBDigest2SQLDigest("shared").unwrap();
        let bytes = allocated_bytes(|| map.DelBatch(&keys[..delete_count]));
        assert!(
            bytes < COUNT * 1024,
            "removing {delete_count} digests allocated {bytes} bytes"
        );
        assert_eq!(snapshot.as_slice(), digests);
        assert_eq!(map.All().len(), COUNT - delete_count);
    }
}

fn seeded_map(digests: &[String]) -> Arc<dyn crate::digestBiMap> {
    let map = crate::newDigestBiMap();
    for digest in digests {
        map.Add("shared".into(), digest.clone());
    }
    map
}

#[test]
fn BenchmarkDigestBiMapDeleteBatch() {
    for count in [1000, 10_000] {
        let digests: Vec<_> = (0..count).map(|id| format!("{id:064x}")).collect();
        let keys: Vec<_> = digests.iter().map(String::as_str).collect();
        for delete_count in [count / 2, count] {
            let mut bytes = [0; 2];
            for batch in [false, true] {
                let map = seeded_map(&digests);
                let start = Instant::now();
                bytes[usize::from(batch)] = allocated_bytes(|| {
                    if batch {
                        map.DelBatch(&keys[..delete_count]);
                    } else {
                        for key in &keys[..delete_count] {
                            map.Del(key);
                        }
                    }
                });
                eprintln!(
                    "size={count} delete={delete_count} batch={batch}: {:?}, {} bytes",
                    start.elapsed(),
                    bytes[usize::from(batch)]
                );
                assert_eq!(map.All().len(), count - delete_count);
            }
            assert!(bytes[1] < bytes[0]);
        }
    }
}

struct CacheRecorder {
    cache: Arc<dyn BindingCache>,
    writes: Mutex<Vec<String>>,
    removals: Mutex<Vec<Vec<String>>>,
}

impl CacheRecorder {
    fn new() -> Self {
        Self {
            cache: crate::newBindingCache(i64::MAX),
            writes: Mutex::default(),
            removals: Mutex::default(),
        }
    }
}

impl BindingCache for CacheRecorder {
    fn MatchingBinding(
        &self,
        db: &str,
        digest: &str,
        tables: &[crate::TableName],
    ) -> (Option<Arc<Binding>>, bool) {
        self.cache.MatchingBinding(db, digest, tables)
    }

    fn GetBinding(&self, digest: &str) -> Option<Arc<Binding>> {
        self.cache.GetBinding(digest)
    }

    fn GetAllBindings(&self) -> Vec<Arc<Binding>> {
        self.cache.GetAllBindings()
    }

    fn SetBinding(&self, digest: String, binding: Arc<Binding>) -> crate::Result<()> {
        self.writes.lock().unwrap().push(digest.clone());
        self.cache.SetBinding(digest, binding)
    }

    fn RemoveBinding(&self, digest: &str) {
        self.RemoveBindings(&[digest]);
    }

    fn RemoveBindings(&self, digests: &[&str]) {
        if !digests.is_empty() {
            self.removals
                .lock()
                .unwrap()
                .push(digests.iter().map(|digest| (*digest).into()).collect());
        }
        self.cache.RemoveBindings(digests);
    }

    fn SetMemCapacity(&self, capacity: i64) {
        self.cache.SetMemCapacity(capacity);
    }

    fn GetMemUsage(&self) -> i64 {
        self.cache.GetMemUsage()
    }

    fn GetMemCapacity(&self) -> i64 {
        self.cache.GetMemCapacity()
    }

    fn Size(&self) -> usize {
        self.cache.Size()
    }

    fn Close(&self) {
        self.cache.Close();
    }
}

fn version(digest: &str, time: i64, status: &str) -> Arc<Binding> {
    Arc::new(Binding {
        SQLDigest: digest.into(),
        BindSQL: format!("SELECT * FROM {digest}.t"),
        Status: status.into(),
        UpdateTime: BindingTime(time),
        TableNames: vec![crate::TableName {
            Schema: "*".into(),
            Name: "t".into(),
            ..crate::TableName::default()
        }],
        ..Binding::default()
    })
}

#[test]
fn TestBindingCacheBatchLoad() {
    use crate::binding_cache::apply_bindings;

    let old = version("digest", 1, StatusEnabled);
    let deleted = version("digest", 2, StatusDeleted);
    let recreated = version("digest", 3, StatusEnabled);
    let equal = version("digest", 2, StatusEnabled);
    let disabled = version("digest", 3, StatusDisabled);
    let cases = [
        (
            "cold recreation",
            None,
            vec![&deleted, &recreated],
            Some(&recreated),
            true,
        ),
        (
            "cached recreation",
            Some(&old),
            vec![&deleted, &recreated],
            Some(&recreated),
            true,
        ),
        (
            "equal-time recreation",
            Some(&old),
            vec![&deleted, &equal],
            Some(&equal),
            true,
        ),
        (
            "newer cached",
            Some(&recreated),
            vec![&old, &deleted],
            Some(&recreated),
            false,
        ),
        (
            "tied cached wins",
            Some(&equal),
            vec![&deleted],
            Some(&equal),
            false,
        ),
        (
            "disabled retained",
            Some(&old),
            vec![&deleted, &disabled],
            Some(&disabled),
            true,
        ),
        (
            "latest deletion",
            Some(&old),
            vec![&old, &deleted, &deleted],
            None,
            true,
        ),
    ];
    for (name, cached, rows, expected, should_remove) in cases {
        let recorder = CacheRecorder::new();
        if let Some(cached) = cached {
            recorder
                .cache
                .SetBinding("digest".into(), cached.clone())
                .unwrap();
        }
        let rows: Vec<_> = rows.into_iter().cloned().collect();
        apply_bindings(&recorder, &rows);
        let removals = recorder.removals.lock().unwrap();
        assert_eq!(removals.len(), usize::from(should_remove), "{name}");
        if should_remove {
            assert_eq!(removals[0], ["digest"], "{name}");
        }
        let writes = recorder.writes.lock().unwrap();
        let actual = recorder.GetBinding("digest");
        if let Some(expected) = expected {
            assert!(Arc::ptr_eq(&actual.unwrap(), expected), "{name}");
            assert_eq!(writes.as_slice(), ["digest"], "{name}");
        } else {
            assert!(actual.is_none(), "{name}");
            assert!(writes.is_empty(), "{name}");
        }
    }

    for cached in [false, true] {
        for deletes in [false, true] {
            let cache = crate::newBindingCache(i64::MAX);
            let a = version("a", 1, StatusEnabled);
            let b = version("b", 2, StatusEnabled);
            if cached {
                cache.SetBinding("a".into(), a.clone()).unwrap();
                cache.SetBinding("b".into(), b.clone()).unwrap();
            }
            let first = if deletes {
                version("a", 2, StatusDeleted)
            } else {
                a.clone()
            };
            let latest = version("a", 3, StatusEnabled);
            let digest = crate::noDBDigestFromBinding(&a).unwrap();
            assert_eq!(digest, crate::noDBDigestFromBinding(&b).unwrap());
            apply_bindings(&*cache, &[first, b.clone(), latest.clone()]);
            let tables = [crate::TableName {
                Name: "t".into(),
                ..crate::TableName::default()
            }];
            let (chosen, matched) = cache.MatchingBinding("db", &digest, &tables);
            assert!(matched);
            assert!(Arc::ptr_eq(
                &chosen.unwrap(),
                if deletes { &b } else { &latest }
            ));
        }
    }
}

#[test]
fn cross_db_digest_map_tracks_add_remove_and_deduplicates() {
    let b1 = raw_binding("b1", "SELECT * FROM db1.t1");
    let b2 = raw_binding("b2", "SELECT * FROM db2.t1");
    let b3 = raw_binding("b3", "SELECT * FROM db2.t3");
    let digest1 = crate::noDBDigestFromBinding(&b1).unwrap();
    let digest3 = crate::noDBDigestFromBinding(&b3).unwrap();
    assert_eq!(digest1, crate::noDBDigestFromBinding(&b2).unwrap());

    let cache = crate::newBindingCache(i64::MAX);
    for binding in [&b1, &b2, &b3] {
        cache
            .SetBinding(binding.SQLDigest.clone(), Arc::clone(binding))
            .unwrap();
    }
    assert_eq!(cache.Size(), 3);

    let map = crate::newDigestBiMap();
    map.Add(digest1.clone(), "b1".to_owned());
    map.Add(digest1.clone(), "b2".to_owned());
    map.Add(digest3.clone(), "b3".to_owned());
    map.Add(digest1.clone(), "b2".to_owned());
    assert_eq!(map.NoDBDigest2SQLDigest(&digest1).unwrap().len(), 2);
    assert_eq!(
        map.NoDBDigest2SQLDigest(&digest3).unwrap().as_slice(),
        ["b3"]
    );
    assert_eq!(map.SQLDigest2NoDBDigest("b2"), Some(digest1.clone()));

    map.Del("b2");
    assert_eq!(
        map.NoDBDigest2SQLDigest(&digest1).unwrap().as_slice(),
        ["b1"]
    );
    assert_eq!(map.SQLDigest2NoDBDigest("b2"), None);
    assert_eq!(map.All().len(), 2);

    cache.RemoveBinding("b2");
    assert!(cache.GetBinding("b2").is_none());
    assert_eq!(cache.Size(), 2);
}

#[test]
fn duplicate_sets_replace_without_growing_usage_or_size() {
    let cache = crate::newBindingCache(i64::MAX);
    let bindings = [
        raw_binding("db1", "SELECT * FROM db1.t1"),
        raw_binding("db2", "SELECT * FROM db2.t1"),
        raw_binding("db3", "SELECT * FROM db3.t1"),
    ];
    for binding in &bindings {
        cache
            .SetBinding(binding.SQLDigest.clone(), Arc::clone(binding))
            .unwrap();
    }
    let usage = cache.GetMemUsage();
    for binding in &bindings {
        cache
            .SetBinding(binding.SQLDigest.clone(), Arc::clone(binding))
            .unwrap();
    }
    assert_eq!(cache.Size(), 3);
    assert_eq!(cache.GetMemUsage(), usage);
}

#[test]
fn invalid_binding_sql_is_rejected_without_mutating_cache() {
    let cache = crate::newBindingCache(i64::MAX);
    let invalid = raw_binding("invalid", "select * from");
    assert!(cache.SetBinding("invalid".to_owned(), invalid).is_err());
    assert_eq!(cache.Size(), 0);
    assert_eq!(cache.GetMemUsage(), 0);
}

#[test]
fn collect_table_names_matches_go_cases() {
    let cases = [
        (
            "select /*+ HASH_JOIN(t1, t2) */ * from t1 t1 join t1 t2 on t1.a=t2.a where t1.b is not null;",
            vec!["t1", "t1"],
        ),
        ("select * from t", vec!["t"]),
        ("select * from t1, t2, t3;", vec!["t1", "t2", "t3"]),
        (
            "select * from t1 where t1.a > (select max(a) from t2);",
            vec!["t1", "t2"],
        ),
        (
            "select * from t1 where t1.a > (select max(a) from t2 where t2.a > (select max(a) from t3));",
            vec!["t1", "t2", "t3"],
        ),
        (
            "select a,b,c,d,* from t1 where t1.a > (select max(a) from t2 where t2.a > (select max(a) from t3));",
            vec!["t1", "t2", "t3"],
        ),
    ];
    for (sql, expected) in cases {
        let statement = crate::Statement {
            SQL: sql.to_owned(),
            ..crate::Statement::default()
        };
        let names: Vec<_> = crate::CollectTableNames(&statement)
            .into_iter()
            .map(|table| table.Name)
            .collect();
        assert_eq!(names, expected, "sql: {sql}");
    }
}

/// 测试辅助函数：按给定的 SQL 摘要与原始 SQL 构造一条绑定。
///
/// 绑定的 `BindSQL` 固定为带 `use_index` 提示的 SQL（提示优化器走指定索引），
/// 状态置为“启用”（enabled），并用 `Arc` 包装以便在缓存与断言之间共享。
fn binding(sql_digest: &str, original_sql: &str) -> std::sync::Arc<crate::Binding> {
    std::sync::Arc::new(crate::Binding {
        OriginalSQL: original_sql.to_owned(),
        BindSQL: "select /*+ use_index(t, idx) */ * from t".to_owned(),
        Status: crate::StatusEnabled.to_owned(),
        SQLDigest: sql_digest.to_owned(),
        ..crate::Binding::default()
    })
}

/// 验证绑定缓存的核心生命周期：写入、按容量淘汰、关闭清空。
///
/// 测试流程：
/// 1. 以恰好能容纳两条绑定的内存容量创建缓存，写入两条绑定并确认缓存大小为 2；
/// 2. 把内存上限（mem capacity）缩小到只够一条绑定，触发淘汰，缓存大小降为 1，
///    且保留的是较新写入的 "digest-2"（体现按访问新旧淘汰的策略）；
/// 3. 关闭缓存后所有条目被清空，缓存大小归零。
#[test]
fn canonical_binding_cache_sets_evicts_and_closes() {
    let first = binding("digest-1", "select * from t where a = 1");
    let second = binding("digest-2", "select * from t where a = 2");
    // 容量取两条绑定内存占用之和（向上取整），保证初始时两条都能放入缓存。
    let capacity = first.size().ceil() as i64 + second.size().ceil() as i64;
    let cache = crate::newBindingCache(capacity);
    cache
        .SetBinding(first.SQLDigest.clone(), std::sync::Arc::clone(&first))
        .unwrap();
    cache
        .SetBinding(second.SQLDigest.clone(), std::sync::Arc::clone(&second))
        .unwrap();
    assert_eq!(cache.Size(), 2);
    // 缩小内存上限到仅容纳一条绑定，应立即触发淘汰。
    cache.SetMemCapacity(first.size().ceil() as i64);
    assert_eq!(cache.Size(), 1);
    assert!(cache.GetBinding("digest-2").is_some());
    cache.Close();
    assert_eq!(cache.Size(), 0);
}
