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

use std::{sync::Mutex, time::Duration};

use astersql_metrics::{
    MVServiceOperationDurationHistogramVec, MVServiceRunEventCounterVec,
    MVServiceTaskStatusGaugeVec,
};

use crate::service::{MVMetricsReporter, MVServiceMetricsSnapshot, TaskExecutorMetricsSnapshot};

#[derive(Default)]
pub struct PrometheusReporter {
    previous: Mutex<[TaskExecutorMetricsSnapshot; 3]>,
}

impl MVMetricsReporter for PrometheusReporter {
    fn report_metrics(&self, snapshot: MVServiceMetricsSnapshot) {
        let mut previous = self.previous.lock().unwrap();
        report_executor("mv_refresh", snapshot.refresh_executor, &mut previous[0]);
        report_executor("mvlog_purge", snapshot.purge_executor, &mut previous[1]);
        report_executor(
            "mvlog_analyze",
            snapshot.mlog_analyze_executor,
            &mut previous[2],
        );
        set_status("service", "mv_total", snapshot.mv_count);
        set_status("service", "mvlog_total", snapshot.mvlog_count);
        set_status(
            "service",
            "mv_refresh_warning",
            snapshot.refresh_warning_count,
        );
        set_status(
            "service",
            "mv_refresh_overdue",
            snapshot.refresh_overdue_count,
        );
        set_status(
            "service",
            "mvlog_accumulation",
            snapshot.log_accumulation_count,
        );
    }

    fn observe_task_duration(&self, task_type: &str, result: &str, duration: Duration) {
        MVServiceOperationDurationHistogramVec
            .with_label_values(&[task_type, result])
            .observe(duration.as_secs_f64());
    }

    fn observe_run_event(&self, event_type: &str) {
        if !event_type.is_empty() {
            MVServiceRunEventCounterVec
                .with_label_values(&["service", event_type])
                .inc();
        }
    }
}

fn report_executor(
    component: &str,
    current: TaskExecutorMetricsSnapshot,
    previous: &mut TaskExecutorMetricsSnapshot,
) {
    for (event, value, old) in [
        (
            "submitted",
            current.submitted_count,
            previous.submitted_count,
        ),
        ("finished", current.finished_count, previous.finished_count),
        ("failed", current.failed_count, previous.failed_count),
        ("timeout", current.timeout_count, previous.timeout_count),
        ("rejected", current.rejected_count, previous.rejected_count),
        (
            "backpressure",
            current.backpressure_count,
            previous.backpressure_count,
        ),
    ] {
        let counter = MVServiceRunEventCounterVec.with_label_values(&[component, event]);
        if value > old {
            counter.inc_by((value - old) as f64);
        }
    }
    for (status, value) in [
        ("running", current.running_count),
        ("waiting", current.waiting_count),
        ("timed_out_running", current.timed_out_running_count),
        ("backpressure_blocked", current.backpressure_blocked),
    ] {
        set_status(component, status, value);
    }
    *previous = current;
}

fn set_status(component: &str, status: &str, value: i64) {
    MVServiceTaskStatusGaugeVec
        .with_label_values(&[component, status])
        .set(value as f64);
}
