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

#![allow(non_snake_case)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::slow_query_cache::{
    SlowQueryCacheReadError, getSlowQueryValueMemUsage, newSlowQueryCache,
    newSlowQueryCacheWithLimits, slowQueryCacheCapacity, slowQueryCacheWriteChanSize,
    slowQueryCacheWriteTask, slowQueryKey, slowQueryKeyOf, slowQueryTimeKey,
};

fn write(cache: &crate::slow_query_cache::slowQueryCache, key: slowQueryKey, sql: &str) {
    cache.handleWrite(slowQueryCacheWriteTask {
        key,
        sql: sql.to_owned(),
    });
}

fn lookup(cache: &crate::slow_query_cache::slowQueryCache, keys: &[slowQueryKey]) -> Vec<String> {
    cache.handleRead(keys)
}

fn eventually(timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        predicate(),
        "condition did not become true before {timeout:?}"
    );
}

#[test]
fn TestSlowQueryCacheReadWrite() {
    let cache = newSlowQueryCache();
    let key = slowQueryKeyOf(123, 1.25, "0123456789abcdef");
    write(&cache, key.clone(), "select 123;");
    assert_eq!(
        lookup(&cache, &[key.clone(), slowQueryKeyOf(456, 2.5, "another")]),
        ["select 123;", ""]
    );
    assert_eq!(key.digest, "0123456789");
}

#[test]
fn TestSlowQueryCacheDuplicateKeyUsesLatestValue() {
    let cache = newSlowQueryCache();
    let key = slowQueryKeyOf(123, 1.25, "0123456789abcdef");
    write(&cache, key.clone(), "select 1;");
    write(&cache, key.clone(), "select 2;");
    assert_eq!(lookup(&cache, std::slice::from_ref(&key)), ["select 2;"]);
    assert_eq!(
        cache.snapshot().memoryUsage,
        getSlowQueryValueMemUsage(&key, "select 1;") + getSlowQueryValueMemUsage(&key, "select 2;")
    );
}

#[test]
fn TestSlowQueryCacheUsesPreallocatedRing() {
    let cache = newSlowQueryCache();
    let initial = cache.snapshot();
    assert_eq!(initial.len, 0);
    assert_eq!(initial.capacity, slowQueryCacheCapacity);
    assert_eq!(slowQueryCacheWriteChanSize, 10);
    assert_eq!(initial.writePos, 0);
    for index in 0..slowQueryCacheCapacity {
        write(
            &cache,
            slowQueryKeyOf(index as u64, 1.0, &index.to_string()),
            "x",
        );
    }
    let full = cache.snapshot();
    assert_eq!(full.len, slowQueryCacheCapacity);
    assert_eq!(full.writePos, 0);
    assert_eq!(lookup(&cache, &[slowQueryKeyOf(0, 1.0, "0")]), ["x"]);
    let new_key = slowQueryKeyOf(slowQueryCacheCapacity as u64, 1.0, "50000");
    write(&cache, new_key.clone(), "new");
    assert_eq!(lookup(&cache, &[slowQueryKeyOf(0, 1.0, "0")]), [""]);
    assert_eq!(lookup(&cache, &[new_key]), ["new"]);
    assert_eq!(cache.snapshot().writePos, 1);
}

#[test]
fn TestSlowQueryCacheEvictsOldestAndFreezesRing() {
    let first = slowQueryKeyOf(1, 1.0, "first-key");
    let second = slowQueryKeyOf(2, 1.0, "second-key");
    let third = slowQueryKeyOf(3, 1.0, "third-key");
    let dropped = slowQueryKeyOf(4, 1.0, "dropped");
    let first_sql = "12345";
    let second_sql = "12345";
    let third_sql = "123456";
    let dropped_sql = "123456789012";
    let after_third = getSlowQueryValueMemUsage(&second, second_sql)
        + getSlowQueryValueMemUsage(&third, third_sql);
    let cache = newSlowQueryCacheWithLimits(4, after_third, 8);
    write(&cache, first.clone(), first_sql);
    write(&cache, second.clone(), second_sql);
    write(&cache, third.clone(), third_sql);
    let frozen = cache.snapshot();
    assert_eq!(frozen.len, 2);
    assert_eq!(frozen.capacity, 4);
    assert!(frozen.frozen);
    assert_eq!(
        lookup(&cache, &[first, second.clone(), third.clone()]),
        ["", second_sql, third_sql]
    );
    let before = cache.snapshot();
    write(&cache, dropped, dropped_sql);
    assert_eq!(cache.snapshot(), before);

    let sqls = [
        "a".repeat(100),
        "b".repeat(100),
        "c".into(),
        "d".into(),
        "e".into(),
        "f".into(),
        "g".into(),
    ];
    let keys = (0..sqls.len())
        .map(|index| {
            slowQueryKeyOf(
                index as u64 + 1,
                1.0,
                &char::from(b'A' + index as u8).to_string(),
            )
        })
        .collect::<Vec<_>>();
    let mem = keys
        .iter()
        .zip(&sqls)
        .map(|(key, sql)| getSlowQueryValueMemUsage(key, sql))
        .collect::<Vec<_>>();
    let budget = mem[0] + mem[1];
    let short = newSlowQueryCacheWithLimits(4, budget, 8);
    for index in 0..2 {
        write(&short, keys[index].clone(), &sqls[index]);
    }
    write(&short, keys[2].clone(), &sqls[2]);
    assert!(short.snapshot().frozen);
    assert_eq!(short.snapshot().len, 2);
    for index in 3..keys.len() {
        write(&short, keys[index].clone(), &sqls[index]);
        assert!(short.snapshot().frozen);
        assert_eq!(short.snapshot().len, 2);
        assert!(short.snapshot().memoryUsage <= budget);
    }
    assert_eq!(lookup(&short, &keys), ["", "", "", "", "", "f", "g"]);
}

#[test]
fn TestSlowQueryCacheDuplicateKeySurvivesEvictionOfOlderCopy() {
    let key = slowQueryKeyOf(1, 1.0, "0123456789zzz");
    let other = slowQueryKeyOf(2, 1.0, "other-digest");
    let two_copies = getSlowQueryValueMemUsage(&key, "0123456789")
        + getSlowQueryValueMemUsage(&key, "abcdefghij");
    let cache = newSlowQueryCacheWithLimits(4, two_copies, 8);
    write(&cache, key.clone(), "0123456789");
    write(&cache, key.clone(), "abcdefghij");
    write(&cache, other.clone(), "12345");
    assert_eq!(
        lookup(&cache, &[key.clone(), other.clone()]),
        ["abcdefghij", "12345"]
    );
    let replacement = slowQueryKeyOf(3, 1.0, "replacement");
    write(&cache, replacement.clone(), "12345");
    assert_eq!(
        lookup(&cache, &[key, other, replacement]),
        ["", "12345", "12345"]
    );
}

#[test]
fn TestSlowQueryCacheDropsOversizedAndUnqueuedSQL() {
    let fits = slowQueryKeyOf(2, 1.0, "fits");
    let fits_mem = getSlowQueryValueMemUsage(&fits, "12345");
    let cache = newSlowQueryCacheWithLimits(4, fits_mem, 2);
    write(&cache, slowQueryKeyOf(1, 1.0, "huge"), "12345678901");
    assert_eq!(cache.snapshot().memoryUsage, 0);
    write(&cache, fits, "12345");
    assert_eq!(cache.snapshot().memoryUsage, fits_mem);
    assert!(cache.tryToCache(slowQueryCacheWriteTask {
        key: slowQueryKeyOf(3, 1.0, "huge"),
        sql: "a".repeat(17),
    }));
    assert!(cache.tryToCache(slowQueryCacheWriteTask {
        key: slowQueryKeyOf(4, 1.0, "queued"),
        sql: "one".into(),
    }));
    assert_eq!(cache.queuedWriteCount(), 2);
    let roomy = newSlowQueryCacheWithLimits(4, fits_mem * 4, 1);
    assert!(roomy.tryToCache(slowQueryCacheWriteTask {
        key: slowQueryKeyOf(5, 1.0, "queued"),
        sql: "12345".into(),
    }));
    assert!(!roomy.tryToCache(slowQueryCacheWriteTask {
        key: slowQueryKeyOf(6, 1.0, "full"),
        sql: "12345".into(),
    }));
    assert_eq!(roomy.queuedWriteCount(), 1);
}

#[test]
fn TestSlowQueryCacheAccountsMemoryOnWorker() {
    let first = slowQueryKeyOf(1, 1.0, "queued");
    let second = slowQueryKeyOf(2, 1.0, "also-queued");
    let first_sql = "a".repeat(10);
    let second_sql = "b".repeat(10);
    let expected = getSlowQueryValueMemUsage(&first, &first_sql)
        + getSlowQueryValueMemUsage(&second, &second_sql);
    let cache = newSlowQueryCacheWithLimits(4, expected, 8);
    assert!(cache.tryToCache(slowQueryCacheWriteTask {
        key: first.clone(),
        sql: first_sql.clone()
    }));
    assert!(cache.tryToCache(slowQueryCacheWriteTask {
        key: second.clone(),
        sql: second_sql.clone()
    }));
    assert_eq!(cache.snapshot().memoryUsage, 0);
    cache.start();
    eventually(Duration::from_secs(1), || {
        cache.getUnredactedQueries(&[first.clone(), second.clone()], || false)
            == Ok(Some(vec![first_sql.clone(), second_sql.clone()]))
    });
    assert_eq!(cache.snapshot().memoryUsage, expected);
    let extra = slowQueryKeyOf(3, 1.0, "extra");
    cache.putIntoCache(extra.clone(), "x".into());
    eventually(Duration::from_secs(1), || {
        cache.getUnredactedQueries(&[first.clone(), second.clone(), extra.clone()], || false)
            == Ok(Some(vec![String::new(), second_sql.clone(), "x".into()]))
    });
    assert!(cache.snapshot().frozen);
    cache.stop();
}

#[test]
fn TestSlowQueryCacheDiagnosticModeDoesNotStartOrEnqueue() {
    let previous = astersql_util_intest::InTest.swap(true, Ordering::SeqCst);
    let restore = astersql_config::diagnosticmode::SetForTest(true);
    let cache = newSlowQueryCache();
    cache.start();
    assert!(!cache.checkRunning());
    let key = slowQueryKeyOf(1, 1.0, "diag");
    cache.putIntoCache(key.clone(), "select 1;".into());
    assert_eq!(cache.queuedWriteCount(), 0);
    assert_eq!(cache.getUnredactedQueries(&[key], || false), Ok(None));
    assert_eq!(cache.queuedReadCount(), 0);
    restore();
    astersql_util_intest::InTest.store(previous, Ordering::SeqCst);
}

#[test]
fn TestSlowQueryCacheLookupRespectsContext() {
    let cache = newSlowQueryCache();
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        cache.getUnredactedQueries(&[slowQueryKeyOf(1, 1.0, "cancelled")], || {
            cancelled.load(Ordering::Acquire)
        }),
        Err(SlowQueryCacheReadError::Cancelled)
    );
}

#[test]
fn TestSlowQueryCacheAsyncReadWrite() {
    let cache = newSlowQueryCache();
    cache.start();
    let missing = slowQueryKeyOf(1, 1.0, "missing");
    assert_eq!(
        cache.getUnredactedQueries(std::slice::from_ref(&missing), || false),
        Ok(Some(vec![String::new()]))
    );
    let key = slowQueryKeyOf(7, 1.5, "0123456789abcdef");
    cache.putIntoCache(key.clone(), "select 1;".into());
    eventually(Duration::from_secs(1), || {
        cache.getUnredactedQueries(std::slice::from_ref(&key), || false)
            == Ok(Some(vec!["select 1;".into()]))
    });
    cache.stop();
}

#[test]
fn TestSlowQueryCacheEntrypointsWithoutWorker() {
    let cache = newSlowQueryCache();
    let key = slowQueryKeyOf(1, 1.0, "missing");
    cache.putIntoCache(key.clone(), "select 1;".into());
    assert_eq!(cache.queuedWriteCount(), 0);
    assert_eq!(cache.getUnredactedQueries(&[key], || false), Ok(None));
    assert_eq!(cache.queuedReadCount(), 0);
}

#[test]
fn TestSlowQueryCacheStopJoinsWorker() {
    let cache = newSlowQueryCacheWithLimits(2, 1024, 1);
    cache.start();
    assert!(cache.checkRunning());
    cache.stop();
    assert!(!cache.checkRunning());
    cache.stop();
    cache.start();
    assert!(cache.checkRunning());
    cache.stop();
}

#[test]
fn TestSlowQueryTimeKeyMatchesSlowLogFormat() {
    let query_time = Duration::from_nanos(123_456_789);
    let formatted = query_time.as_secs_f64().to_string();
    let parsed = formatted.parse::<f64>().unwrap();
    assert_eq!(parsed, slowQueryTimeKey(query_time));
}
