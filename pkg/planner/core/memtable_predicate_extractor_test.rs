// Copyright 2026 AsterSQL.

use super::{MetricSummaryTableExtractor, MetricTableExtractor, Predicate, PredicateValue};

fn string(value: &str) -> PredicateValue {
    PredicateValue::String(value.to_owned())
}

#[test]
fn test_extract_helper_commit_63cd22c() {
    use super::StatementsSummaryExtractor;

    let predicates = [
        Predicate::Le("summary_begin_time".into(), PredicateValue::I64(100)),
        Predicate::Ge("summary_end_time".into(), PredicateValue::I64(200)),
    ];
    let mut extractor = StatementsSummaryExtractor::default();
    assert_eq!(extractor.ExtractPredicates(&predicates), predicates);
    assert!(!extractor.SkipRequest);
    assert!(extractor.CoarseTimeRange.is_none());
}

#[test]
fn test_extract_time_range_commit_8d826c0() {
    use expression_dependency::{
        Column, NewSchema, ParseSimpleExpr, SplitCNFItems, WithInputSchemaAndNames, mysql, types,
    };
    use std::sync::Arc;

    crate::InstallPlannerExpressionFactory().unwrap();
    let columns = [0, 1].map(|index| {
        let mut column = Column::default();
        column.UniqueID = index + 1;
        column.Index = index as isize;
        column.RetType = Some(*types::NewFieldType(mysql::TypeDatetime));
        column
    });
    let schema = NewSchema(columns.into());
    let names = ["summary_begin_time", "summary_end_time"].map(|name| {
        Some(Arc::new(types::FieldName {
            ColName: parser_ast_dependency::NewCIStr(name),
            ..Default::default()
        }))
    });
    let names = types::NameSlice(names.into());
    let eval = exprstatic_dependency::NewEvalContext(vec![exprstatic_dependency::WithLocation(
        chrono_tz::Australia::Lord_Howe,
    )]);
    let context = exprstatic_dependency::NewExprContext(vec![exprstatic_dependency::WithEvalCtx(
        Arc::new(eval),
    )]);
    let condition = ParseSimpleExpr(
        &context,
        "summary_begin_time <= '2024-10-06 03:00:00' AND summary_end_time >= '2024-10-06 02:15:00'",
        vec![WithInputSchemaAndNames(&schema, names.Shallow(), None)],
    )
    .unwrap();
    let mut extractor = super::StatementsSummaryExtractor::default();
    let predicates = SplitCNFItems(condition.as_ref());
    assert_eq!(predicates.len(), 2);
    extractor.ExtractTimePredicates(&context, &schema, &names, &predicates);
    assert!(!extractor.SkipRequest);
    let range = extractor.CoarseTimeRange.unwrap();
    assert_eq!(range.StartTime.to_rfc3339(), "0001-01-01T00:00:00+00:00");
    assert_eq!(range.EndTime.to_rfc3339(), "2024-10-05T16:00:00+00:00");
}

#[test]
fn metric_extractor_excludes_value_from_labels() {
    let predicates = vec![Predicate::Eq("value".into(), string("42"))];
    let mut extractor = MetricTableExtractor::default();

    let remaining = extractor.ExtractPredicates(&predicates);

    assert_eq!(remaining, predicates);
    assert!(extractor.LabelConditions.is_empty());
}

#[test]
fn metric_extractor_does_not_reject_numeric_quantiles_by_range() {
    let mut extractor = MetricTableExtractor::default();

    let remaining =
        extractor.ExtractPredicates(&[Predicate::Eq("quantile".into(), PredicateValue::F64(1.5))]);

    assert!(remaining.is_empty());
    assert!(!extractor.SkipRequest);
    assert_eq!(extractor.Quantiles.into_iter().collect::<Vec<_>>(), ["1.5"]);
}

#[test]
fn metric_summary_keeps_quantile_predicate_like_go() {
    let quantile = Predicate::Eq("quantile".into(), PredicateValue::F64(0.99));
    let metric = Predicate::Eq("metrics_name".into(), string("TiKV_cpu"));
    let mut extractor = MetricSummaryTableExtractor::default();

    let remaining = extractor.ExtractPredicates(&[quantile.clone(), metric]);

    assert_eq!(remaining, vec![quantile]);
    assert_eq!(
        extractor.MetricsNames.into_iter().collect::<Vec<_>>(),
        ["tikv_cpu"]
    );
    assert_eq!(
        extractor.Quantiles.into_iter().collect::<Vec<_>>(),
        ["0.99"]
    );
}

#[test]
fn like_extraction_distinguishes_prefilters_and_raw_display_patterns() {
    use super::LikeEscape;
    use super::memtable_predicate_extractor::extract_like_pattern;
    let like = Predicate::LikeWithEscape(
        "table_name".into(),
        "%#_%".into(),
        LikeEscape::Constant(b'#'),
    );
    assert_eq!(
        extract_like_pattern(&like, "table_name", true, true),
        Some(("^.*_.*$".into(), true))
    );
    assert_eq!(
        extract_like_pattern(&like, "table_name", true, false),
        Some(("%#_%".into(), false))
    );
    let ilike = Predicate::Ilike(
        "table_name".into(),
        "%FOO%".into(),
        LikeEscape::Constant(b'\\'),
    );
    assert_eq!(
        extract_like_pattern(&ilike, "table_name", true, true),
        Some(("^.*foo.*$".into(), false))
    );
    let disjunction = Predicate::Or(vec![ilike, like]);
    assert_eq!(
        extract_like_pattern(&disjunction, "table_name", true, true),
        None
    );
    let equality = Predicate::Eq("message".into(), string("a.b+"));
    assert_eq!(
        extract_like_pattern(&equality, "message", false, true),
        Some((r"^a\.b\+$".into(), false))
    );
    let regexp = Predicate::Regexp("message".into(), "^FOO$".into());
    assert_eq!(
        extract_like_pattern(&regexp, "message", false, true),
        Some(("^FOO$".into(), false))
    );
}

#[test]
fn test_extract_commit_f0dda3a() {
    let mut extractor = super::TikvRegionPeersExtractor::default();
    let residual = Predicate::Eq("is_leader".into(), PredicateValue::I64(1));
    for invalid in ["not-an-id", "18446744073709551616", "+1"] {
        let predicates = [
            Predicate::Eq("region_id".into(), string(invalid)),
            residual.clone(),
        ];
        assert!(extractor.ExtractPredicates(&predicates).is_empty());
        assert!(extractor.SkipRequest);
        assert_eq!(extractor.ExplainInfo(), "skip_request:true");
    }

    let predicates = [
        Predicate::In(
            "store_id".into(),
            vec![
                string("bad"),
                string("0"),
                string("2"),
                PredicateValue::U64(u64::MAX),
            ],
        ),
        residual.clone(),
    ];
    assert_eq!(extractor.ExtractPredicates(&predicates), [residual.clone()]);
    assert!(!extractor.SkipRequest);
    assert_eq!(extractor.StoreIDs, [2, u64::MAX].into_iter().collect());

    assert_eq!(
        extractor.ExtractPredicates(std::slice::from_ref(&residual)),
        [residual]
    );
    assert!(!extractor.SkipRequest);
    assert!(extractor.RegionIDs.is_empty() && extractor.StoreIDs.is_empty());
}
