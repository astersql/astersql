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

use prometheus::{CounterVec, GaugeVec, Histogram, HistogramOpts, HistogramVec, Opts};
use std::sync::LazyLock;

pub static MVServiceTaskStatusGaugeVec: LazyLock<GaugeVec> = LazyLock::new(|| {
    GaugeVec::new(
        Opts::new(
            "tidb_mv_service_task_status",
            "Number of MV service and task executor tasks by component and status type.",
        ),
        &["component", "type"],
    )
    .expect("fixed MV task status definition")
});

pub static MVServiceOperationDurationHistogramVec: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "tidb_mv_service_operation_duration_seconds",
            "Bucketed histogram of MV service operation duration.",
        )
        .buckets(
            prometheus::exponential_buckets(0.001, 2.0, 20).expect("fixed MV operation buckets"),
        ),
        &["type", "result"],
    )
    .expect("fixed MV operation duration definition")
});

static SCHEDULE_DURATION: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::with_opts(HistogramOpts::new(
        "tidb_mv_service_refresh_schedule_duration_seconds",
        "Bucketed histogram of the interval between two successful MV service refreshes, excluding the current refresh duration.",
    ).buckets(prometheus::exponential_buckets(1.0, 2.0, 25).expect("fixed MV histogram buckets")))
    .expect("fixed MV histogram definition")
});

pub static MVServiceRunEventCounterVec: LazyLock<CounterVec> = LazyLock::new(|| {
    CounterVec::new(
        Opts::new(
            "tidb_mv_service_run_event_total",
            "Counter of MV service scheduler and task executor events by component and event type.",
        ),
        &["component", "type"],
    )
    .expect("fixed MV run event definition")
});

pub fn InitMVMetrics() {
    for status in [
        "mv_total",
        "mvlog_total",
        "mv_refresh_warning",
        "mv_refresh_overdue",
        "mvlog_accumulation",
        "panic",
    ] {
        MVServiceTaskStatusGaugeVec.with_label_values(&["service", status]);
    }
    LazyLock::force(&MVServiceOperationDurationHistogramVec);
    LazyLock::force(&MVServiceRunEventCounterVec);
    LazyLock::force(&SCHEDULE_DURATION);
}

pub fn MVServiceRefreshScheduleDurationHistogram() -> &'static Histogram {
    &SCHEDULE_DURATION
}
