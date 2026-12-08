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

use crate::{
    service::MVService,
    service_settings::{Config, TaskBackpressureConfig},
    task_handler::MLogAnalyzeTask,
    task_handler_test::{MockSessionPool, TestHelper, make_service, wait_until},
    time_proxy::current_clock,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
    thread,
    time::Duration,
};

#[test]
fn TestNewMVServiceConfig() {
    let helper = Arc::new(TestHelper::default());
    let mut config = Config::default();
    config.task_max_concurrency = 3;
    config.refresh_task_concurrency_ratio = 0.6;
    config.refresh_task_timeout = Duration::from_secs(42);
    config.purge_task_timeout = Duration::from_secs(84);
    config.fetch_interval = Duration::from_secs(37);
    config.basic_interval = Duration::from_secs(2);
    config.server_refresh_interval = Duration::from_secs(9);
    config.retry_base_delay = Duration::from_secs(3);
    config.retry_max_delay = Duration::from_secs(21);
    config.server_consistent_hash_replicas = 17;
    config.mlog_analyze_task_concurrency = 5;
    config.task_backpressure = TaskBackpressureConfig {
        cpu_threshold: 0.7,
        mem_threshold: 0.8,
        delay: Duration::from_millis(500),
    };
    let service = make_service(helper, config);
    assert_eq!(service.task_concurrency(), (2, 1));
    assert_eq!(service.mlog_analyze_executor.max_concurrency(), 5);
    assert_eq!(service.refresh_task_concurrency_ratio(), 0.6);
    assert_eq!(service.fetch_interval(), Duration::from_secs(37));
    assert_eq!(
        service.retry_delay_config(),
        (Duration::from_secs(3), Duration::from_secs(21))
    );
    assert_eq!(service.task_backpressure_config(), config.task_backpressure);

    let helper = Arc::new(TestHelper::default());
    let mut normalized = Config::default();
    normalized.task_max_concurrency = 1;
    normalized.refresh_task_concurrency_ratio = -1.0;
    let normalized = make_service(helper, normalized);
    assert_eq!(normalized.task_concurrency(), (1, 1));
    assert_eq!(normalized.refresh_task_concurrency_ratio(), 0.6);

    let mut invalid_retry = Config::default();
    invalid_retry.retry_base_delay = Duration::from_secs(10);
    invalid_retry.retry_max_delay = Duration::from_secs(2);
    assert!(
        std::panic::catch_unwind(|| {
            MVService::new(
                crate::server_maintainer::Cancellation::default(),
                Arc::new(MockSessionPool),
                Arc::new(TestHelper::default()),
                invalid_retry,
            );
        })
        .is_err()
    );

    let mut invalid_backpressure = Config::default();
    invalid_backpressure.task_backpressure.cpu_threshold = -1.0;
    assert!(
        std::panic::catch_unwind(|| {
            MVService::new(
                crate::server_maintainer::Cancellation::default(),
                Arc::new(MockSessionPool),
                Arc::new(TestHelper::default()),
                invalid_backpressure,
            );
        })
        .is_err()
    );
}

#[test]
fn TestMVServiceUpdateConfigs() {
    let helper = Arc::new(TestHelper::default());
    let service = make_service(helper, Config::default());

    service.set_fetch_interval(Duration::from_secs(2)).unwrap();
    assert_eq!(service.fetch_interval(), Duration::from_secs(2));
    assert!(service.set_fetch_interval(Duration::ZERO).is_err());
    assert!(
        service
            .set_fetch_interval(Duration::from_micros(500))
            .is_err()
    );

    let backpressure = TaskBackpressureConfig {
        cpu_threshold: 0.7,
        mem_threshold: 0.8,
        delay: Duration::from_secs(1),
    };
    service.set_task_backpressure_config(backpressure).unwrap();
    assert_eq!(service.task_backpressure_config(), backpressure);
    assert!(service.mlog_analyze_executor.has_backpressure_controller());
    service
        .set_task_backpressure_config(TaskBackpressureConfig::default())
        .unwrap();
    assert_eq!(
        service.task_backpressure_config(),
        TaskBackpressureConfig::default()
    );
    assert!(!service.mlog_analyze_executor.has_backpressure_controller());
    assert!(
        service
            .set_task_backpressure_config(TaskBackpressureConfig {
                cpu_threshold: -1.0,
                ..TaskBackpressureConfig::default()
            })
            .is_err()
    );

    service
        .set_retry_delay_config(Duration::from_secs(2), Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        service.retry_delay_config(),
        (Duration::from_secs(2), Duration::from_secs(10))
    );
    assert_eq!(service.retry_delay(0), Duration::from_secs(2));
    assert_eq!(service.retry_delay(2), Duration::from_secs(4));
    assert_eq!(service.retry_delay(10), Duration::from_secs(10));
    assert!(
        service
            .set_retry_delay_config(Duration::ZERO, Duration::from_secs(10))
            .is_err()
    );
    assert!(
        service
            .set_retry_delay_config(Duration::from_secs(10), Duration::from_secs(2))
            .is_err()
    );

    service.set_task_max_concurrency(10);
    service.set_refresh_task_concurrency_ratio(0.6);
    assert_eq!(service.task_concurrency(), (6, 4));
    service.set_refresh_task_concurrency_ratio(0.9);
    assert_eq!(service.task_concurrency(), (9, 1));
    service.set_task_max_concurrency(2);
    assert_eq!(service.task_concurrency(), (1, 1));
}

fn mlog_analyze_task(id: i64) -> (i64, MLogAnalyzeTask) {
    (
        id,
        MLogAnalyzeTask {
            schema_name: "test".to_owned(),
            log_name: format!("mlog_{id}"),
            reason: "too many modifications".to_owned(),
            ratio: 0.5,
        },
    )
}

#[test]
fn TestMVServiceMLogAnalyzeScanSubmitsTasks() {
    let helper = Arc::new(TestHelper::default());
    helper.set_analyze_tasks(BTreeMap::from([mlog_analyze_task(42)]));
    let service = make_service(helper.clone(), Config::default());
    assert!(service.sch.init());
    service.sch.refresh().unwrap();
    service.mlog_analyze_executor.run();

    service.maybe_scan_mlog_analyze(current_clock().now());
    wait_until(|| helper.analyze_calls.lock().unwrap().as_slice() == [42]);
    wait_until(|| !service.mlog_analyze_task_submitted_for_test(42));

    service.mlog_analyze_executor.close();
}

#[test]
fn TestMVServiceMLogAnalyzeScanFailureWaitsUntilNextInterval() {
    let helper = Arc::new(TestHelper::default());
    helper.set_analyze_fetch_error(Some("scan failed".to_owned()));
    let service = make_service(helper.clone(), Config::default());
    let now = current_clock().now();

    service.maybe_scan_mlog_analyze(now);
    wait_until(|| helper.analyze_fetch_calls.load(Ordering::SeqCst) == 1);
    service.maybe_scan_mlog_analyze(now);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(helper.analyze_fetch_calls.load(Ordering::SeqCst), 1);

    service.mlog_analyze_executor.close();
}

#[test]
fn TestMVServiceMLogAnalyzeTaskDedupAndNoImmediateRetry() {
    let helper = Arc::new(TestHelper::default());
    helper.set_analyze_delay(Duration::from_millis(50));
    let service = make_service(helper.clone(), Config::default());
    service.mlog_analyze_executor.run();
    let tasks = BTreeMap::from([mlog_analyze_task(7)]);

    service.analyze_mlogs_for_test(tasks.clone());
    service.analyze_mlogs_for_test(tasks);
    wait_until(|| helper.analyze_calls.lock().unwrap().len() == 1);
    wait_until(|| !service.mlog_analyze_task_submitted_for_test(7));
    assert_eq!(helper.analyze_calls.lock().unwrap().as_slice(), [7]);

    service.mlog_analyze_executor.close();
}

#[test]
fn TestMVServiceMLogAnalyzeSubmitRejectedCleansDedupState() {
    let helper = Arc::new(TestHelper::default());
    let service = make_service(helper, Config::default());
    service.mlog_analyze_executor.close();

    service.analyze_mlogs_for_test(BTreeMap::from([mlog_analyze_task(9)]));

    assert!(!service.mlog_analyze_task_submitted_for_test(9));
    assert_eq!(
        service
            .mlog_analyze_executor
            .metrics
            .rejected
            .load(Ordering::SeqCst),
        1
    );
}

#[test]
fn TestMVServiceFullChainSimulation() {
    let helper = Arc::new(TestHelper::default());
    let mut config = Config::default();
    config.task_max_concurrency = 2;
    config.basic_interval = Duration::from_millis(5);
    config.server_refresh_interval = Duration::from_millis(10);
    config.fetch_interval = Duration::from_secs(60);
    config.retry_base_delay = Duration::from_millis(10);
    config.retry_max_delay = Duration::from_millis(20);
    let service = make_service(helper.clone(), config);
    let now = current_clock().now();
    service.set_last_meta_fetch(now);
    helper.set_refresh_result(Ok(Some(now + 60_000_000_000)));
    helper.set_purge_result(Ok(Some(now + 60_000_000_000)));

    let runner = {
        let service = service.clone();
        thread::spawn(move || service.run())
    };
    wait_until(|| helper.server_refresh_calls.load(Ordering::SeqCst) > 0);

    helper.set_metadata(
        BTreeMap::from([(2001, now - 1_000_000_000)]),
        BTreeMap::from([(1001, now - 1_000_000_000)]),
    );
    service.notify_ddl_change();
    wait_until(|| {
        helper.last_purge_id.load(Ordering::SeqCst) == 2001
            && helper.last_refresh_id.load(Ordering::SeqCst) == 1001
    });
    wait_until(|| service.combined_task_executor_metrics().finished_count >= 2);

    helper.set_refresh_result(Err("refresh failed".to_owned()));
    helper.set_purge_result(Err("purge failed".to_owned()));
    helper.set_metadata(
        BTreeMap::from([(2002, current_clock().now() - 1_000_000)]),
        BTreeMap::from([(1002, current_clock().now() - 1_000_000)]),
    );
    service.notify_ddl_change();
    wait_until(|| {
        helper.last_purge_id.load(Ordering::SeqCst) == 2002
            && helper.last_refresh_id.load(Ordering::SeqCst) == 1002
    });
    wait_until(|| service.combined_task_executor_metrics().failed_count >= 2);

    helper.set_refresh_result(Ok(Some(current_clock().now() + 60_000_000_000)));
    helper.set_purge_result(Ok(Some(current_clock().now() + 60_000_000_000)));
    wait_until(|| service.combined_task_executor_metrics().finished_count >= 6);

    helper.set_metadata(BTreeMap::new(), BTreeMap::new());
    service.notify_ddl_change();
    wait_until(|| service.pending_task_counts() == (0, 0));

    service.ctx.cancel();
    runner.join().unwrap();
    let metrics = service.combined_task_executor_metrics();
    assert!(metrics.submitted_count >= 6);
    assert!(metrics.finished_count >= 6);
    assert!(metrics.failed_count >= 2);
    assert_eq!(metrics.running_count, 0);
    assert_eq!(metrics.waiting_count, 0);
}
