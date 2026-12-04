// Copyright 2026 AsterSQL.

use super::materialized_view::{InitMVMetrics, MVServiceTaskStatusGaugeVec};
use prometheus::core::Collector;

#[test]
fn test_initmv_metrics_commit_cf72743() {
    InitMVMetrics();
    let families = MVServiceTaskStatusGaugeVec.collect();
    for status in [
        "mv_refresh_warning",
        "mv_refresh_overdue",
        "mvlog_accumulation",
    ] {
        assert!(
            families
                .iter()
                .flat_map(|family| family.get_metric())
                .any(|metric| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.name() == "type" && label.value() == status)
                }),
            "missing service gauge {status}"
        );
    }
}
