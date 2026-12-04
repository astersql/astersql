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

// `Sleep` 单元测试（对齐 Go timeutil 用例）。
//
// 验证取消令牌先于长睡眠触发时返回 Cancelled，且实际耗时介于超时与睡眠时长之间。

use std::time::{Duration, Instant};

use astersql_util_timeutil::time::{CancellationToken, Sleep, SleepError};

/// 短超时取消长 Sleep：结果为 Cancelled，耗时落在合理区间。
#[tokio::test(flavor = "current_thread")]
async fn test_sleep() {
    let context_timeout = Duration::from_millis(10);
    let sleep_time = Duration::from_secs(10);
    let now = Instant::now();
    let context = CancellationToken::new();
    let timeout_context = context.clone();

    let timeout = tokio::spawn(async move {
        tokio::time::sleep(context_timeout).await;
        timeout_context.cancel();
    });

    let result = Sleep(&context, sleep_time).await;
    timeout.await.expect("timeout task must finish");

    let elapsed = now.elapsed();
    assert_eq!(result, Err(SleepError::Cancelled));
    assert!(elapsed > context_timeout, "elapsed {elapsed:?}");
    assert!(elapsed < sleep_time, "elapsed {elapsed:?}");
}

#[test]
#[allow(non_snake_case)]
fn TestIsUniqueLocalTime() {
    use astersql_util_timeutil::time::UniqueLocalTime;
    use chrono::{DateTime, Utc};
    use chrono_tz::{America::New_York, Asia::Shanghai, Australia::Lord_Howe};

    for (zone, instant, unique) in [
        (New_York, "2024-11-03T01:30:00.123456789-04:00", false),
        (New_York, "2024-11-03T01:30:00.123456789-05:00", false),
        (New_York, "2024-11-03T00:59:59.999999999-04:00", true),
        (New_York, "2024-11-03T02:00:00-05:00", true),
        (New_York, "2024-03-10T01:59:59-05:00", true),
        (New_York, "2024-03-10T03:00:00-04:00", true),
        (Lord_Howe, "2024-04-07T01:45:00+11:00", false),
        (Lord_Howe, "2024-04-07T01:45:00+10:30", false),
        (Lord_Howe, "2024-04-07T01:29:59+11:00", true),
        (Lord_Howe, "2024-04-07T02:00:00+10:30", true),
        (chrono_tz::UTC, "2024-11-03T01:30:00Z", true),
        (Shanghai, "2024-11-03T01:30:00+08:00", true),
    ] {
        let utc = DateTime::parse_from_rfc3339(instant)
            .unwrap()
            .with_timezone(&Utc);
        let civil = utc.with_timezone(&zone).naive_local();
        // Enumerate UTC instants independently of chrono's local-time mapping.
        let matches: Vec<_> = (-240..=240)
            .map(|minute| utc + chrono::Duration::minutes(minute))
            .filter(|candidate| candidate.with_timezone(&zone).naive_local() == civil)
            .collect();
        assert_eq!(matches.len() == 1, unique, "{zone} {instant}");
        let resolved = UniqueLocalTime(&zone, &civil).map(|time| time.with_timezone(&Utc));
        assert_eq!(resolved, unique.then_some(utc), "{zone} {instant}");
    }
}
