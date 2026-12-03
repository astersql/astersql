// Copyright 2026 AsterSQL.

use crate::index_auto_presplit::{
    AutoPreSplitConfig, AutoPreSplitEligibility, AutoPreSplitPlanState, DistributionStats,
    HistogramPoint, plan_auto_pre_split, plan_auto_pre_split_in_time_zone,
};
use crate::index_cop::Datum;
use astersql_parser_mysql::r#type::{TypeDatetime, TypeTimestamp};
use astersql_tablecodec::EncodeIndexSeekKey;
use astersql_types::datum::NewTimeDatum;
use astersql_types::time::{CoreTime, FromDate, NewTime, Time};
use astersql_util_codec::{DecodeAsDateTime, EncodeKey};
use astersql_util_timeutil::time_zone::Location;

fn config() -> AutoPreSplitConfig {
    AutoPreSplitConfig {
        min_table_rows: 10,
        min_stats_healthy: 80,
        boundary_ratio_step: 0.2,
    }
}

fn eligible() -> AutoPreSplitEligibility {
    AutoPreSplitEligibility {
        table_id: 42,
        index_id: 7,
        has_leading_column: true,
        row_count: 100,
        stats_healthy: Some(100),
        ..Default::default()
    }
}

#[test]
fn topn_and_histogram_are_merged_and_sampled_like_go() {
    let stats = DistributionStats {
        stats_version: 2,
        null_count: 25,
        top_n: vec![
            (Datum::Int(10), 25),
            (Datum::Int(50), 14),
            (Datum::Int(90), 11),
        ],
        histogram: vec![
            HistogramPoint::new(Datum::Int(20), 10),
            HistogramPoint::new(Datum::Int(40), 20),
            HistogramPoint::new(Datum::Int(60), 30),
            HistogramPoint::new(Datum::Int(80), 40),
            HistogramPoint::new(Datum::Int(100), 50),
        ],
    };

    let plan = plan_auto_pre_split(&eligible(), &stats, config()).expect("plan AUTO split");
    assert_eq!(plan.state, AutoPreSplitPlanState::Planned);
    assert_eq!(
        plan.boundary_rows,
        vec![
            vec![Datum::Null],
            vec![Datum::Int(10)],
            vec![Datum::Int(50)],
            vec![Datum::Int(80)],
        ]
    );
    assert_eq!(
        plan.split_keys.len(),
        4,
        "NULL plus three non-NULL distribution boundaries"
    );
}

fn stat_time(day: i32, hour: i32, column_type: u8) -> Time {
    NewTime(FromDate(2026, 1, day, hour, 0, 0, 0), column_type, 0)
}

#[test]
fn TestPlanAutoPreSplitIndexRegionsTopN_timestamp() {
    let location = Location::fixed("+05", 5 * 60 * 60).unwrap();
    let codec_location = "Etc/GMT-5".parse().unwrap();
    let eligibility = eligible();
    let local = stat_time(1, 15, TypeTimestamp);
    let encoded = EncodeKey(codec_location, Vec::new(), vec![NewTimeDatum(local)]).unwrap();
    let (remaining, top_n) = DecodeAsDateTime(&encoded, TypeTimestamp, codec_location).unwrap();
    assert!(remaining.is_empty());

    let utc = stat_time(1, 10, TypeTimestamp);
    let mut stats = DistributionStats {
        stats_version: 2,
        histogram: vec![HistogramPoint::new(Datum::MysqlTime(utc), 20)],
        ..Default::default()
    };
    let expected_key =
        EncodeIndexSeekKey(eligibility.table_id, eligibility.index_id, Some(encoded)).0;
    let plan = |stats: &DistributionStats, config| {
        plan_auto_pre_split_in_time_zone(
            &eligibility,
            stats,
            config,
            Some(TypeTimestamp),
            &location,
        )
        .unwrap()
    };
    let histogram_only = plan(&stats, config());
    assert_eq!(histogram_only.split_keys, vec![expected_key.clone()]);
    assert_eq!(
        histogram_only.boundary_rows,
        vec![vec![Datum::MysqlTime(local)]]
    );

    stats
        .top_n
        .push((Datum::MysqlTime(top_n.GetMysqlTime()), 15));
    let merged = plan(&stats, config());
    assert_eq!(merged.split_keys, vec![expected_key]);
    assert_eq!(merged.boundary_rows, histogram_only.boundary_rows);

    // With a later bound, the first bound reaches the median exactly at 15 + 20.
    let median = AutoPreSplitConfig {
        boundary_ratio_step: 0.5,
        ..config()
    };
    stats.histogram.push(HistogramPoint::new(
        Datum::MysqlTime(stat_time(2, 10, TypeTimestamp)),
        20 + 35,
    ));
    assert_eq!(plan(&stats, median).boundary_rows, merged.boundary_rows);
    stats.histogram[1].cumulative_count += 1;
    assert_eq!(
        plan(&stats, median).boundary_rows,
        vec![vec![Datum::MysqlTime(stat_time(2, 15, TypeTimestamp))]]
    );
}

#[test]
fn TestPlanAutoPreSplitIndexRegionsTopN_timestamp_edges() {
    let location = Location::fixed("+05", 5 * 60 * 60).unwrap();
    let zero = NewTime(CoreTime(0), TypeTimestamp, 0);
    let datetime = stat_time(1, 10, TypeDatetime);
    let plan = |upper, column_type| {
        let stats = DistributionStats {
            stats_version: 2,
            histogram: vec![HistogramPoint::new(Datum::MysqlTime(upper), 20)],
            ..Default::default()
        };
        plan_auto_pre_split_in_time_zone(
            &eligible(),
            &stats,
            config(),
            Some(column_type),
            &location,
        )
    };
    assert_eq!(
        plan(zero, TypeTimestamp).unwrap().boundary_rows,
        vec![vec![Datum::MysqlTime(zero)]]
    );
    assert_eq!(
        plan(datetime, TypeDatetime).unwrap().boundary_rows,
        vec![vec![Datum::MysqlTime(datetime)]]
    );
    let invalid = stat_time(0, 10, TypeTimestamp);
    assert!(plan(invalid, TypeTimestamp).is_err());
}

#[test]
fn one_hot_value_crossing_multiple_thresholds_is_emitted_once() {
    let stats = DistributionStats {
        stats_version: 2,
        top_n: vec![(Datum::Int(10), 60)],
        histogram: vec![
            HistogramPoint::new(Datum::Int(20), 20),
            HistogramPoint::new(Datum::Int(40), 40),
        ],
        ..Default::default()
    };

    let plan = plan_auto_pre_split(&eligible(), &stats, config()).expect("plan AUTO split");
    assert_eq!(
        plan.boundary_rows,
        vec![vec![Datum::Int(10)], vec![Datum::Int(20)]]
    );
}

#[test]
fn unreliable_statistics_are_skipped_with_specific_reasons() {
    let stats = DistributionStats {
        stats_version: 2,
        top_n: vec![(Datum::Int(1), 100)],
        ..Default::default()
    };
    let cases = [
        (
            AutoPreSplitEligibility {
                partitioned: true,
                ..eligible()
            },
            "partitioned table",
        ),
        (
            AutoPreSplitEligibility {
                partial_index: true,
                ..eligible()
            },
            "partial index",
        ),
        (
            AutoPreSplitEligibility {
                leading_string_prefix: true,
                ..eligible()
            },
            "leading string column uses prefix index",
        ),
        (
            AutoPreSplitEligibility {
                stats_healthy: None,
                ..eligible()
            },
            "stats health unavailable",
        ),
        (
            AutoPreSplitEligibility {
                stats_healthy: Some(79),
                ..eligible()
            },
            "stats health 79 below threshold 80",
        ),
        (
            AutoPreSplitEligibility {
                row_count: 9,
                ..eligible()
            },
            "row count 9 below threshold 10",
        ),
    ];

    for (eligibility, reason) in cases {
        let plan = plan_auto_pre_split(&eligibility, &stats, config()).unwrap();
        assert_eq!(plan.state, AutoPreSplitPlanState::Skipped);
        assert_eq!(plan.skip_reason.as_deref(), Some(reason));
    }

    let legacy = DistributionStats {
        stats_version: 1,
        ..stats
    };
    let plan = plan_auto_pre_split(&eligible(), &legacy, config()).unwrap();
    assert_eq!(
        plan.skip_reason.as_deref(),
        Some("leading column stats version 1 is not Analyze V2")
    );
}

#[test]
fn invalid_distribution_is_an_error_but_missing_distribution_is_a_skip() {
    let invalid = DistributionStats {
        stats_version: 2,
        null_count: -1,
        ..Default::default()
    };
    assert_eq!(
        plan_auto_pre_split(&eligible(), &invalid, config()),
        Err("leading column statistics have negative null count -1".into())
    );

    let missing = DistributionStats {
        stats_version: 2,
        ..Default::default()
    };
    let plan = plan_auto_pre_split(&eligible(), &missing, config()).unwrap();
    assert_eq!(plan.state, AutoPreSplitPlanState::Skipped);
    assert_eq!(
        plan.skip_reason.as_deref(),
        Some("no usable leading column distribution")
    );
}

#[test]
fn manual_policy_overrides_auto_and_auto_failures_are_best_effort() {
    use crate::index_auto_presplit::{PreSplitMode, run_pre_split, select_pre_split_mode};
    use crate::index_presplit::SplitError;

    let mode = select_pre_split_mode(Some(vec![vec![Datum::Int(1)]]), true);
    assert!(matches!(mode, PreSplitMode::Manual(_)));
    let manual = run_pre_split(
        mode,
        || panic!("AUTO planner must not run for a manual policy"),
        |_| Err(SplitError::Split("manual failed".into())),
    );
    assert_eq!(manual, Err(SplitError::Split("manual failed".into())));

    let auto = run_pre_split(
        PreSplitMode::Auto,
        || Err("statistics unavailable".into()),
        |_| panic!("split must not run when AUTO planning fails"),
    );
    assert_eq!(auto, Ok(None));
}
