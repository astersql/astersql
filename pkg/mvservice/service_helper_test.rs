// Copyright 2026 AsterSQL.

use crate::server_maintainer::{ServerInfo, latest_server_infos_by_instance};

#[test]
#[allow(non_snake_case)]
fn TestServerHelperLoadAllTiDBMVRefresh() {
    use crate::{
        service::{MViewTask, RefreshAlertIdentity},
        time_proxy::unix,
    };

    let task = MViewTask::new(101, unix(900, 0))
        .with_refresh_alert_metadata(
            Some(RefreshAlertIdentity {
                schema_name: "test".to_owned(),
                view_name: "mv".to_owned(),
                warning_seconds: 60,
                overdue_seconds: 300,
            }),
            123_456_789,
            Some(unix(800, 0)),
        )
        .with_persisted_refresh_alert_state(Some("warning".to_owned()), true);

    assert_eq!(task.next_refresh(), unix(900, 0));
    assert_eq!(
        task.persisted_refresh_alert_state(),
        (Some("warning".to_owned()), true)
    );
}

#[test]
fn test_94c5102_latest_server_infos_by_instance_keeps_newest_ddl_id() {
    let server = |id: &str, port, start_timestamp| ServerInfo {
        id: id.into(),
        ip: "::1".into(),
        port,
        start_timestamp,
    };
    let newest = server("latest", 4000, 3);
    let another = server("another", 4001, 1);
    let old = server("old", 4000, 2);
    for input in [
        [old.clone(), newest.clone(), another.clone()],
        [another.clone(), newest.clone(), old.clone()],
    ] {
        let servers = latest_server_infos_by_instance(input);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers["latest"], newest);
        assert_eq!(servers["another"], another);
    }
}

#[test]
fn test_94c5102_reporter_preserves_cumulative_counter_on_reset() {
    use crate::metrics_reporter::PrometheusReporter;
    use crate::service::{
        MVMetricsReporter, MVServiceMetricsSnapshot, TaskExecutorMetricsSnapshot,
    };
    let reporter = PrometheusReporter::default();
    let finished = astersql_metrics::MVServiceRunEventCounterVec
        .with_label_values(&["mv_refresh", "finished"]);
    let purge = astersql_metrics::MVServiceRunEventCounterVec
        .with_label_values(&["mvlog_purge", "finished"]);
    let start = (finished.get(), purge.get());
    let report = |refresh, purge| {
        reporter.report_metrics(MVServiceMetricsSnapshot {
            refresh_executor: TaskExecutorMetricsSnapshot {
                finished_count: refresh,
                ..Default::default()
            },
            purge_executor: TaskExecutorMetricsSnapshot {
                finished_count: purge,
                ..Default::default()
            },
            ..Default::default()
        })
    };
    report(3, 1);
    report(3, 1);
    report(1, 2);
    report(2, 2);
    assert_eq!(finished.get() - start.0, 4.0);
    assert_eq!(purge.get() - start.1, 2.0);
}

#[test]
fn test_commit_cf72743_prometheus_reporter_publishes_all_alert_counts() {
    use crate::metrics_reporter::PrometheusReporter;
    use crate::service::{MVMetricsReporter, MVServiceMetricsSnapshot};
    let reporter = PrometheusReporter::default();
    reporter.report_metrics(MVServiceMetricsSnapshot {
        refresh_warning_count: 2,
        refresh_overdue_count: 3,
        log_accumulation_count: 4,
        ..Default::default()
    });
    for (kind, value) in [
        ("mv_refresh_warning", 2.0),
        ("mv_refresh_overdue", 3.0),
        ("mvlog_accumulation", 4.0),
    ] {
        assert_eq!(
            astersql_metrics::MVServiceTaskStatusGaugeVec
                .with_label_values(&["service", kind])
                .get(),
            value
        );
    }
}
