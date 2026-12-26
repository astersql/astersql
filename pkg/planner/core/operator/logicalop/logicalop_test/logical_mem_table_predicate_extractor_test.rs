// Copyright 2026 AsterSQL.
// Copyright 2019 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

// 内存表（mem table）谓词抽取器单元测试。
// 将 WHERE 条件解析为对集群配置、日志、指标与 information_schema 等内存表的过滤参数。

use memtable_extractors::*;
use model::{MaterializedViewBaseInfo, MaterializedViewInfo, MaterializedViewLogInfo, TableInfo};
use parser_ast::NewCIStr;

/// 构造字符串谓词值。
fn text(value: &str) -> PredicateValue {
    PredicateValue::String(value.to_owned())
}

/// 校验集群配置表：节点类型与实例条件被抽取且无需再保留。
#[test]
fn TestClusterConfigTableExtractor() {
    let mut extractor = ClusterTableExtractor::default();
    let remained = extractor.ExtractPredicates(&[
        Predicate::In("type".into(), vec![text("TiKV"), text("TiDB")]),
        Predicate::Eq("instance".into(), text("127.0.0.1:20160")),
    ]);
    assert!(remained.is_empty());
    assert_eq!(
        extractor.NodeTypes,
        ["tidb".into(), "tikv".into()].into_iter().collect()
    );
    assert!(!extractor.SkipRequest);

    let remaining = extractor.ExtractPredicates(&[
        Predicate::In("type".into(), vec![text("TiKV"), text("PD")]),
        Predicate::In("type".into(), vec![text("TiKV"), text("TiDB")]),
        Predicate::Eq("instance".into(), text("TiKV-0:20160")),
        Predicate::Eq("unhandled".into(), text("keep")),
    ]);
    assert_eq!(extractor.NodeTypes, ["tikv".into()].into_iter().collect());
    assert_eq!(
        extractor.Instances,
        ["TiKV-0:20160".into()].into_iter().collect()
    );
    assert!(!extractor.SkipRequest);
    assert_eq!(remaining, [Predicate::Eq("unhandled".into(), text("keep"))]);

    extractor.ExtractPredicates(&[
        Predicate::Eq("type".into(), text("tikv")),
        Predicate::Eq("type".into(), text("tidb")),
    ]);
    assert!(extractor.SkipRequest);
}

/// 校验集群日志表：时间窗口、消息模式与日志级别抽取。
#[test]
fn TestClusterLogTableExtractor() {
    let mut extractor = ClusterLogTableExtractor::default();
    let remained = extractor.ExtractPredicates(&[
        Predicate::Ge("time".into(), PredicateValue::I64(100)),
        Predicate::Le("time".into(), PredicateValue::I64(200)),
        Predicate::Like("message".into(), "%raft%".into()),
        Predicate::In("level".into(), vec![text("ERROR"), text("WARN")]),
    ]);
    assert!(remained.is_empty());
    assert_eq!((extractor.StartTime, extractor.EndTime), (100, 200));
    assert_eq!(extractor.Patterns, vec!["^.*raft.*$"]);
    assert!(extractor.LogLevels.contains("error"));

    let remaining = extractor.ExtractPredicates(&[
        Predicate::Gt("time".into(), PredicateValue::I64(100)),
        Predicate::Lt("time".into(), PredicateValue::I64(200)),
        Predicate::In("level".into(), vec![text("ERROR"), text("WARN")]),
        Predicate::Eq("other".into(), text("keep")),
    ]);
    assert_eq!((extractor.StartTime, extractor.EndTime), (101, 199));
    assert_eq!(
        extractor.LogLevels,
        ["error".into(), "warn".into()].into_iter().collect()
    );
    assert_eq!(remaining, [Predicate::Eq("other".into(), text("keep"))]);

    extractor.ExtractPredicates(&[
        Predicate::Eq("level".into(), text("error")),
        Predicate::Eq("level".into(), text("warn")),
    ]);
    assert!(extractor.SkipRequest);
}

/// 校验指标表：实例、分位数与时间范围，并生成 PromQL。
#[test]
fn TestMetricTableExtractor() {
    let mut extractor = MetricTableExtractor::default();
    let remained = extractor.ExtractPredicates(&[
        Predicate::Eq("instance".into(), text("tidb-0")),
        Predicate::In(
            "quantile".into(),
            vec![PredicateValue::F64(0.9), PredicateValue::F64(0.99)],
        ),
        Predicate::Ge("time".into(), PredicateValue::I64(10)),
        Predicate::Le("time".into(), PredicateValue::I64(20)),
    ]);
    assert_eq!(remained, [Predicate::Eq("instance".into(), text("tidb-0"))]);
    assert_eq!(extractor.StartTime, 10);
    assert_eq!(extractor.EndTime, 20);
    assert_eq!(
        extractor.GetMetricTablePromQL("tidb_query_duration"),
        r#"tidb_query_duration{instance=\"tidb-0\"}"#
    );

    let remaining = extractor.ExtractPredicates(&[
        Predicate::Eq("instance".into(), text("tidb-0")),
        Predicate::In("instance".into(), vec![text("tidb-0"), text("tidb-1")]),
        Predicate::Eq("quantile".into(), PredicateValue::F64(0.9)),
        Predicate::Ge("time".into(), PredicateValue::I64(10)),
        Predicate::Le("time".into(), PredicateValue::I64(20)),
        Predicate::Eq("unhandled".into(), text("keep")),
    ]);
    assert_eq!(
        extractor.LabelConditions["instance"],
        ["tidb-0".into()].into_iter().collect()
    );
    assert_eq!(extractor.Quantiles, ["0.9".into()].into_iter().collect());
    assert_eq!((extractor.StartTime, extractor.EndTime), (10, 20));
    assert_eq!(
        remaining,
        [
            Predicate::Eq("instance".into(), text("tidb-0")),
            Predicate::In("instance".into(), vec![text("tidb-0"), text("tidb-1")]),
            Predicate::Eq("unhandled".into(), text("keep")),
        ]
    );

    extractor.ExtractPredicates(&[Predicate::Eq("quantile".into(), PredicateValue::F64(1.1))]);
    assert!(!extractor.SkipRequest);

    let remained = extractor.ExtractPredicates(&[
        Predicate::In(
            "quantile".into(),
            vec![PredicateValue::F64(0.999), PredicateValue::F64(0.95)],
        ),
        Predicate::In(
            "quantile".into(),
            vec![PredicateValue::F64(0.99), PredicateValue::F64(0.95)],
        ),
    ]);
    assert!(remained.is_empty());
    assert_eq!(extractor.Quantiles, ["0.95".into()].into_iter().collect());

    extractor.ExtractPredicates(&[
        Predicate::Ge("time".into(), PredicateValue::I64(20)),
        Predicate::Le("time".into(), PredicateValue::I64(10)),
    ]);
    assert!(extractor.SkipRequest);
}

/// 校验指标摘要表：指标名与分位数集合。
#[test]
fn TestMetricsSummaryTableExtractor() {
    let mut extractor = MetricSummaryTableExtractor::default();
    let remained = extractor.ExtractPredicates(&[
        Predicate::In("metrics_name".into(), vec![text("cpu"), text("memory")]),
        Predicate::Eq("quantile".into(), PredicateValue::F64(0.99)),
    ]);
    assert_eq!(
        remained,
        [Predicate::Eq("quantile".into(), PredicateValue::F64(0.99))]
    );
    assert_eq!(extractor.MetricsNames.len(), 2);
    assert!(extractor.Quantiles.contains("0.99"));

    extractor.ExtractPredicates(&[
        Predicate::In("metrics_name".into(), vec![text("cpu"), text("disk")]),
        Predicate::In("metrics_name".into(), vec![text("cpu"), text("memory")]),
    ]);
    assert_eq!(extractor.MetricsNames, ["cpu".into()].into_iter().collect());
    extractor.ExtractPredicates(&[
        Predicate::Eq("metrics_name".into(), text("cpu")),
        Predicate::Eq("metrics_name".into(), text("memory")),
    ]);
    assert!(extractor.SkipRequest);

    let remained = extractor.ExtractPredicates(&[
        Predicate::In(
            "quantile".into(),
            vec![PredicateValue::F64(0.999), PredicateValue::F64(0.95)],
        ),
        Predicate::In(
            "quantile".into(),
            vec![PredicateValue::F64(0.99), PredicateValue::F64(0.95)],
        ),
        Predicate::Eq("other".into(), text("keep")),
    ]);
    assert_eq!(extractor.Quantiles, ["0.95".into()].into_iter().collect());
    assert_eq!(
        remained,
        [
            Predicate::In(
                "quantile".into(),
                vec![PredicateValue::F64(0.999), PredicateValue::F64(0.95)]
            ),
            Predicate::In(
                "quantile".into(),
                vec![PredicateValue::F64(0.99), PredicateValue::F64(0.95)]
            ),
            Predicate::Eq("other".into(), text("keep")),
        ]
    );
}

/// 校验巡检结果表：规则与检查项过滤。
#[test]
fn TestInspectionResultTableExtractor() {
    let mut extractor = InspectionResultTableExtractor::default();
    extractor.ExtractPredicates(&[
        Predicate::Eq("rule".into(), text("config")),
        Predicate::In(
            "item".into(),
            vec![text("ddl.lease"), text("raftstore.sync-log")],
        ),
    ]);
    assert!(extractor.Rules.contains("config"));
    assert_eq!(extractor.Items.len(), 2);

    extractor.ExtractPredicates(&[
        Predicate::In("rule".into(), vec![text("ddl"), text("config")]),
        Predicate::In("rule".into(), vec![text("config"), text("slow_query")]),
        Predicate::Eq("item".into(), text("ddl.lease")),
    ]);
    assert_eq!(extractor.Rules, ["config".into()].into_iter().collect());
    extractor.ExtractPredicates(&[
        Predicate::Eq("item".into(), text("ddl.lease")),
        Predicate::Eq("item".into(), text("other")),
    ]);
    assert!(extractor.SkipInspection);
}

/// 校验巡检摘要表：规则与指标名。
#[test]
fn TestInspectionSummaryTableExtractor() {
    let mut extractor = InspectionSummaryTableExtractor::default();
    extractor.ExtractPredicates(&[
        Predicate::Eq("rule".into(), text("query-summary")),
        Predicate::Eq("metrics_name".into(), text("qps")),
    ]);
    assert!(extractor.Rules.contains("query-summary"));
    assert!(extractor.MetricNames.contains("qps"));

    extractor.ExtractPredicates(&[
        Predicate::In("rule".into(), vec![text("ddl"), text("config")]),
        Predicate::In("rule".into(), vec![text("config"), text("slow_query")]),
        Predicate::In("metrics_name".into(), vec![text("qps"), text("latency")]),
        Predicate::In("metrics_name".into(), vec![text("qps"), text("errors")]),
    ]);
    assert_eq!(extractor.Rules, ["config".into()].into_iter().collect());
    assert_eq!(extractor.MetricNames, ["qps".into()].into_iter().collect());
}

/// 校验巡检规则表：规则类型集合。
#[test]
fn TestInspectionRuleTableExtractor() {
    let mut extractor = InspectionRuleTableExtractor::default();
    extractor.ExtractPredicates(&[Predicate::In(
        "type".into(),
        vec![text("inspection"), text("summary")],
    )]);
    assert_eq!(extractor.Types.len(), 2);

    extractor.ExtractPredicates(&[
        Predicate::Eq("type".into(), text("inspection")),
        Predicate::Eq("type".into(), text("summary")),
    ]);
    assert!(extractor.SkipRequest);
}

/// 校验热点 Region 历史表：时间、Region ID 与 Leader 标记。
/// Region 是 TiKV 的数据分片单位。
#[test]
fn TestTiDBHotRegionsHistoryTableExtractor() {
    let mut extractor = HotRegionsHistoryTableExtractor::default();
    extractor.ExtractPredicates(&[
        Predicate::Ge("update_time".into(), PredicateValue::I64(100)),
        Predicate::Le("update_time".into(), PredicateValue::I64(200)),
        Predicate::In(
            "region_id".into(),
            vec![PredicateValue::I64(1), PredicateValue::I64(2)],
        ),
        Predicate::Eq("is_leader".into(), PredicateValue::Bool(true)),
    ]);
    assert_eq!(extractor.RegionIDs, [1, 2].into_iter().collect());
    assert!(extractor.IsLeaders.contains(&true));
    assert!(!extractor.SkipRequest);

    let remaining = extractor.ExtractPredicates(&[
        Predicate::Gt("update_time".into(), PredicateValue::I64(100)),
        Predicate::Lt("update_time".into(), PredicateValue::I64(200)),
        Predicate::In(
            "region_id".into(),
            vec![PredicateValue::I64(1), PredicateValue::I64(2)],
        ),
        Predicate::In(
            "region_id".into(),
            vec![PredicateValue::I64(2), PredicateValue::I64(3)],
        ),
        Predicate::Eq("is_learner".into(), PredicateValue::Bool(false)),
        Predicate::Eq("type".into(), text("read")),
        Predicate::Eq("other".into(), text("keep")),
    ]);
    assert_eq!((extractor.StartTime, extractor.EndTime), (101, 199));
    assert_eq!(extractor.RegionIDs, [2].into_iter().collect());
    assert_eq!(extractor.IsLearners, [false].into_iter().collect());
    assert_eq!(
        extractor.HotRegionTypes,
        ["read".into()].into_iter().collect()
    );
    assert_eq!(remaining, [Predicate::Eq("other".into(), text("keep"))]);

    extractor.ExtractPredicates(&[
        Predicate::Eq("region_id".into(), PredicateValue::I64(1)),
        Predicate::Eq("region_id".into(), PredicateValue::I64(2)),
    ]);
    assert!(extractor.SkipRequest);
}

/// 校验 TiKV Region Peer 表：Region 与 Store 过滤。
#[test]
fn TestTikvRegionPeersExtractor() {
    let mut extractor = TikvRegionPeersExtractor::default();
    for (field, valid) in [("region_id", 100), ("store_id", 200)] {
        for predicate in [
            Predicate::Eq(field.into(), PredicateValue::I64(-1)),
            Predicate::Eq(field.into(), PredicateValue::I64(0)),
            Predicate::In(
                field.into(),
                vec![PredicateValue::I64(-1), PredicateValue::I64(0)],
            ),
        ] {
            assert!(extractor.ExtractPredicates(&[predicate]).is_empty());
            assert!(extractor.SkipRequest);
            assert!(extractor.RegionIDs.is_empty() && extractor.StoreIDs.is_empty());
        }

        let mixed = Predicate::In(
            field.into(),
            vec![-1, 0, valid]
                .into_iter()
                .map(PredicateValue::I64)
                .collect(),
        );
        assert!(extractor.ExtractPredicates(&[mixed]).is_empty());
        assert!(!extractor.SkipRequest);
        let (ids, other) = if field == "region_id" {
            (&extractor.RegionIDs, &extractor.StoreIDs)
        } else {
            (&extractor.StoreIDs, &extractor.RegionIDs)
        };
        assert_eq!(*ids, [valid as u64].into_iter().collect());
        assert!(other.is_empty());
    }

    extractor.ExtractPredicates(&[
        Predicate::In(
            "region_id".into(),
            vec![PredicateValue::I64(1), PredicateValue::I64(2)],
        ),
        Predicate::Eq("store_id".into(), PredicateValue::I64(3)),
    ]);
    assert_eq!(extractor.RegionIDs, [1, 2].into_iter().collect());
    assert!(extractor.StoreIDs.contains(&3));

    extractor.ExtractPredicates(&[
        Predicate::In(
            "region_id".into(),
            vec![PredicateValue::I64(1), PredicateValue::I64(2)],
        ),
        Predicate::In(
            "region_id".into(),
            vec![PredicateValue::I64(2), PredicateValue::I64(3)],
        ),
    ]);
    assert_eq!(extractor.RegionIDs, [2].into_iter().collect());
    extractor.ExtractPredicates(&[
        Predicate::Eq("store_id".into(), PredicateValue::I64(1)),
        Predicate::Eq("store_id".into(), PredicateValue::I64(2)),
    ]);
    assert!(extractor.SkipRequest);
}

/// 校验 information_schema.COLUMNS：库名、表名与列名模式。
#[test]
fn TestColumns() {
    let mut extractor = InfoSchemaColumnsExtractor::NewInfoSchemaColumnsExtractor();
    for predicates in [
        vec![Predicate::Eq("column_name".into(), text("t"))],
        vec![Predicate::Eq("column_name".into(), text("T"))],
        vec![Predicate::Eq("table_schema".into(), text("TEST"))],
        vec![Predicate::Eq("table_name".into(), text("TEST"))],
        vec![Predicate::Eq("table_name".into(), text("a"))],
        vec![
            Predicate::In("table_name".into(), vec![text("TEST"), text("t")]),
            Predicate::In("column_name".into(), vec![text("A"), text("b")]),
        ],
    ] {
        assert_eq!(extractor.ExtractPredicates(&predicates), predicates);
    }
    assert!(extractor.Base.Has("column_name", "a"));
    assert!(!extractor.Base.Has("column_name", "c"));
    extractor.ExtractPredicates(&[
        Predicate::Eq("table_schema".into(), text("Test")),
        Predicate::In("table_name".into(), vec![text("t1"), text("t2")]),
        Predicate::Like("column_name".into(), "id%".into()),
    ]);
    assert!(extractor.Base.Has("table_schema", "test"));
    assert_eq!(extractor.Base.ColPredicates["table_name"].len(), 2);
    assert_eq!(extractor.Base.LikePatterns["column_name"], vec!["id%"]);

    extractor.ExtractPredicates(&[Predicate::Like("column_name".into(), "ID\\_%".into())]);
    assert!(extractor.Base.Has("column_name", "id_customer"));
    assert!(!extractor.Base.Has("column_name", "identity"));
}

/// 校验 TiKV Region 状态表：按 table_id 过滤并有序返回。
#[test]
fn TestTikvRegionStatusExtractor() {
    let mut extractor = TiKVRegionStatusExtractor::default();
    extractor.ExtractPredicates(&[Predicate::In(
        "table_id".into(),
        vec![PredicateValue::I64(2), PredicateValue::I64(1)],
    )]);
    assert_eq!(extractor.GetTablesID(), vec![1, 2]);

    extractor.ExtractPredicates(&[
        Predicate::In(
            "table_id".into(),
            vec![PredicateValue::I64(1), PredicateValue::I64(2)],
        ),
        Predicate::In(
            "table_id".into(),
            vec![PredicateValue::I64(2), PredicateValue::I64(3)],
        ),
    ]);
    assert_eq!(extractor.GetTablesID(), vec![2]);
}

/// 校验预处理语句场景下抽取器状态相互独立。
#[test]
fn TestExtractorInPreparedStmt() {
    let template = |value| vec![Predicate::Eq("table_name".into(), text(value))];
    let mut first = InfoSchemaTablesExtractor::NewInfoSchemaTablesExtractor();
    let mut second = InfoSchemaTablesExtractor::NewInfoSchemaTablesExtractor();
    first.ExtractPredicates(&template("t1"));
    second.ExtractPredicates(&template("t2"));
    assert!(first.HasTableName("t1"));
    assert!(!first.HasTableName("t2"));
    assert!(second.HasTableName("t2"));
}

/// 校验表约束 information_schema 抽取：库名与主键约束。
#[test]
fn TestInfoSchemaTableExtract() {
    let mut extractor =
        InfoSchemaTableConstraintsExtractor::NewInfoSchemaTableConstraintsExtractor();
    extractor.ExtractPredicates(&[
        Predicate::Eq("constraint_schema".into(), text("test")),
        Predicate::Eq("constraint_name".into(), text("PRIMARY")),
    ]);
    assert!(extractor.HasConstraintSchema("test"));
    assert!(extractor.HasPrimaryKey());
    assert!(!extractor.Base.SkipRequest);

    extractor.ExtractPredicates(&[
        Predicate::Eq("constraint_name".into(), text("primary")),
        Predicate::Eq("constraint_name".into(), text("foreign")),
    ]);
    assert!(extractor.Base.SkipRequest);
}

fn mv_table(id: i64, name: &str) -> TableInfo {
    TableInfo {
        ID: id,
        Name: NewCIStr(name),
        ..Default::default()
    }
}

#[test]
fn port_bb23c55235_tidb_mlogs_filters_base_and_deduplicates_logs() {
    let mut base = mv_table(1, "base");
    base.MaterializedViewBase = Some(MaterializedViewBaseInfo {
        MLogID: 2,
        MViewIDs: vec![3],
    });
    let mut duplicate = mv_table(4, "duplicate");
    duplicate.MaterializedViewBase = Some(MaterializedViewBaseInfo {
        MLogID: 2,
        MViewIDs: vec![3],
    });
    let mut log = mv_table(2, "$mlog$base");
    log.MaterializedViewLog = Some(MaterializedViewLogInfo {
        BaseTableID: 1,
        ..Default::default()
    });
    let candidates = vec![
        (NewCIStr("z"), log),
        (NewCIStr("test"), base),
        (NewCIStr("other"), duplicate),
    ];
    let mut extractor = InfoSchemaTiDBMLogsExtractor::NewInfoSchemaTiDBMLogsExtractor();
    extractor.ExtractPredicates(&[Predicate::Eq("base_table_schema".into(), text("test"))]);
    assert!(extractor.HasBaseTablePredicates());
    assert!(!extractor.HasMLogPredicates());
    let (log_schemas, logs, base_schemas, bases) =
        extractor.ListSchemasAndTablesByBase(&candidates);
    assert_eq!(log_schemas[0].L, "z");
    assert_eq!(logs[0].ID, 2);
    assert_eq!(base_schemas[0].L, "test");
    assert_eq!(bases[0].ID, 1);
    assert_eq!(logs.len(), 1);
}

#[test]
fn port_bb23c55235_dependency_extractor_maps_mlog_and_mview_to_base() {
    let mut base = mv_table(1, "base");
    base.MaterializedViewBase = Some(MaterializedViewBaseInfo {
        MLogID: 2,
        MViewIDs: vec![3],
    });
    let mut log = mv_table(2, "$mlog$base");
    log.MaterializedViewLog = Some(MaterializedViewLogInfo {
        BaseTableID: 1,
        ..Default::default()
    });
    let mut view = mv_table(3, "mv");
    view.MaterializedView = Some(MaterializedViewInfo {
        BaseTableIDs: vec![1],
        ..Default::default()
    });
    let candidates = vec![
        (NewCIStr("test"), base),
        (NewCIStr("test"), log),
        (NewCIStr("analytics"), view),
    ];
    let mut extractor = InfoSchemaTiDBTableMViewDependenciesExtractor::NewInfoSchemaTiDBTableMViewDependenciesExtractor();
    extractor.ExtractPredicates(&[
        Predicate::Eq("mlog_id".into(), PredicateValue::I64(2)),
        Predicate::Eq("mview_schema".into(), text("analytics")),
        Predicate::Eq("mview_name".into(), text("mv")),
    ]);
    assert!(extractor.HasMLogPredicates());
    assert!(extractor.HasMViewPredicates());
    assert!(!extractor.HasTablePredicates());
    assert_eq!(extractor.ListSchemasAndTablesByMLog(&candidates).1[0].ID, 1);
    assert_eq!(
        extractor.ListSchemasAndTablesByMView(&candidates).1[0].ID,
        1
    );
    assert!(extractor.Filter("mview_name", "other"));
}

fn summary_input() -> (expression::Schema, expression::types::NameSlice) {
    use expression::{Column, NewSchema, mysql, types};

    let columns = [0, 1].map(|index| {
        let mut column = Column::default();
        column.UniqueID = index + 1;
        column.Index = index as isize;
        column.RetType = Some(*types::NewFieldType(mysql::TypeDatetime));
        column
    });
    let names = ["summary_begin_time", "summary_end_time"].map(|name| {
        Some(std::sync::Arc::new(types::FieldName {
            ColName: NewCIStr(name),
            ..Default::default()
        }))
    });
    (NewSchema(columns.into()), types::NameSlice(names.into()))
}

fn summary_context(
    zone: chrono_tz::Tz,
    params: Vec<expression::types::Datum>,
) -> exprstatic::ExprContext {
    let eval = exprstatic::NewEvalContext(vec![
        exprstatic::WithLocation(zone),
        exprstatic::WithParamList(params),
    ]);
    exprstatic::NewExprContext(vec![exprstatic::WithEvalCtx(std::sync::Arc::new(eval))])
}

fn summary_prepared_comparisons(
    ctx: &exprstatic::ExprContext,
    schema: &expression::Schema,
    params: &[expression::types::Datum],
    cast: bool,
) -> Vec<expression::ExprBox> {
    use expression::{BuildCastFunction, Constant, NewFunction, ParamMarker, ast, mysql, types};

    let datetime = types::NewFieldType(mysql::TypeDatetime);
    schema
        .Columns
        .iter()
        .zip(params)
        .enumerate()
        .map(|(index, (column, value))| {
            let kind = if cast {
                mysql::TypeVarString
            } else {
                mysql::TypeLonglong
            };
            let mut marker = Constant::with_type(value.clone(), *types::NewFieldType(kind));
            marker.ParamMarker = Some(ParamMarker::new(index));
            let marker: expression::ExprBox = Box::new(marker);
            let bound = if cast {
                BuildCastFunction(ctx, &marker, &datetime)
            } else {
                NewFunction(
                    ctx,
                    ast::FromUnixTime,
                    datetime.as_ref().clone(),
                    vec![marker],
                )
                .unwrap()
            };
            assert!(
                bound
                    .as_any()
                    .downcast_ref::<Constant>()
                    .unwrap()
                    .DeferredExpr
                    .is_some()
            );
            let op = if index == 0 { ast::LE } else { ast::GE };
            NewFunction(
                ctx,
                op,
                *types::NewFieldType(mysql::TypeTiny),
                vec![Box::new(column.clone()), bound],
            )
            .unwrap()
        })
        .collect()
}

#[test]
fn TestStatementsSummaryExtractorPreparedTimeRange() {
    use expression::{Constant, NewFunction, NewFunctionBase, ast, mysql, types};
    use types::NewIntDatum;

    let (schema, names) = summary_input();
    let cases = [
        [1_577_923_200, 1_577_836_800],
        [1_577_836_800, 1_577_836_800],
    ];
    let params = cases[0].map(NewIntDatum);
    let ctx = summary_context(chrono_tz::UTC, params.to_vec());
    let predicates = summary_prepared_comparisons(&ctx, &schema, &params, false);
    let mut extractor = StatementsSummaryExtractor::default();
    for [end, start] in cases {
        let ctx = summary_context(chrono_tz::UTC, vec![NewIntDatum(end), NewIntDatum(start)]);
        assert!(ctx.IsUseCache());
        extractor.ExtractTimePredicates(&ctx, &schema, &names, &predicates);
        assert!(!ctx.IsUseCache());
        let range = extractor.CoarseTimeRange.unwrap();
        assert_eq!(range.StartTime.timestamp(), start);
        assert_eq!(range.EndTime.timestamp(), end);
    }
    let ctx = summary_context(chrono_tz::UTC, vec![NewIntDatum(1), NewIntDatum(2)]);
    extractor.ExtractTimePredicates(&ctx, &schema, &names, &predicates);
    assert!(!ctx.IsUseCache());
    assert!(!extractor.SkipRequest);
    assert!(extractor.CoarseTimeRange.is_none());

    let [end, start] = cases[0];
    let fixed_offset = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
    let eval = exprstatic::NewEvalContext(vec![
        exprstatic::WithFixedTimeZone(Some(fixed_offset)),
        exprstatic::WithParamList(vec![NewIntDatum(end), NewIntDatum(start)]),
    ]);
    let ctx = exprstatic::NewExprContext(vec![exprstatic::WithEvalCtx(std::sync::Arc::new(eval))]);
    extractor.ExtractTimePredicates(&ctx, &schema, &names, &predicates);
    let range = extractor.CoarseTimeRange.unwrap();
    assert_eq!(
        (range.StartTime.timestamp(), range.EndTime.timestamp()),
        (start, end)
    );

    let ctx = summary_context(chrono_tz::UTC, vec![]);
    let mut bound = Constant::with_type(
        types::Datum::default(),
        *types::NewFieldType(mysql::TypeDatetime),
    );
    bound.DeferredExpr = Some(
        NewFunctionBase(
            &ctx,
            ast::Rand,
            *types::NewFieldType(mysql::TypeDouble),
            vec![],
        )
        .unwrap(),
    );
    let volatile = NewFunction(
        &ctx,
        ast::LE,
        *types::NewFieldType(mysql::TypeTiny),
        vec![Box::new(schema.Columns[0].clone()), Box::new(bound)],
    )
    .unwrap();
    extractor.ExtractTimePredicates(&ctx, &schema, &names, &[volatile]);
    assert!(extractor.CoarseTimeRange.is_none());
    assert!(ctx.IsUseCache());
}

#[test]
fn TestStatementsSummaryExtractorPreparedTimeRangeDST() {
    use expression::types::NewStringDatum;

    let (schema, names) = summary_input();
    for (zone, wall_time, unique) in [
        (chrono_tz::America::New_York, "2024-11-03 01:30:00", false),
        (chrono_tz::America::New_York, "2024-03-10 02:30:00", false),
        (
            chrono_tz::Australia::Lord_Howe,
            "2024-04-07 01:45:00",
            false,
        ),
        (
            chrono_tz::Australia::Lord_Howe,
            "2024-10-06 02:15:00",
            false,
        ),
        (chrono_tz::America::New_York, "2024-11-03 03:30:00", true),
        (chrono_tz::UTC, "2024-11-03 01:30:00", true),
    ] {
        let params = vec![NewStringDatum(wall_time.into()); 2];
        let ctx = summary_context(zone, params.clone());
        let predicates = summary_prepared_comparisons(&ctx, &schema, &params, true);
        let mut extractor = StatementsSummaryExtractor::default();
        extractor.ExtractTimePredicates(&ctx, &schema, &names, &predicates);
        assert!(!extractor.SkipRequest, "{zone} {wall_time}");
        assert_eq!(
            extractor.CoarseTimeRange.is_some(),
            unique,
            "{zone} {wall_time}"
        );
    }
}

#[test]
fn TestStatementsSummaryExtractorConservativeTimeRange() {
    use expression::{ParseSimpleExpr, SplitCNFItems, WithInputSchemaAndNames};

    astersql_planner_core::InstallPlannerExpressionFactory().unwrap();
    let (schema, names) = summary_input();
    let ctx = summary_context(chrono_tz::UTC, vec![]);
    for (predicate, expected) in [
        (
            "summary_begin_time <= '2022-12-27 02:01:00' AND summary_end_time >= '2022-12-27 02:02:00'",
            None,
        ),
        (
            "summary_begin_time < '2022-12-27 02:05:00' AND summary_end_time > '2022-12-27 02:05:00'",
            Some(("2022-12-27T02:05:00Z", "2022-12-27T02:05:00Z")),
        ),
        (
            "'2022-12-27 02:00:00.000500' > summary_begin_time AND '2022-12-27 02:00:00' <= summary_end_time",
            Some(("2022-12-27T02:00:00Z", "2022-12-27T02:00:00.000500Z")),
        ),
        ("summary_begin_time <= '3001-01-18 23:59:59'", None),
        ("summary_end_time >= '1000-01-01 00:00:00'", None),
        (
            "summary_begin_time <= '3001-01-18 23:59:59' AND summary_end_time >= '2022-12-27 02:00:00'",
            Some(("2022-12-27T02:00:00Z", "9999-12-31T23:59:59.999999Z")),
        ),
        (
            "summary_end_time > '2262-04-11 23:47:16.854775'",
            Some(("2262-04-11T23:47:16.854775Z", "9999-12-31T23:59:59.999999Z")),
        ),
        ("summary_begin_time <= '2262-04-11 23:47:16.854776'", None),
        (
            "summary_begin_time < '1677-09-21 00:12:43.145225'",
            Some(("0001-01-01T00:00:00Z", "1677-09-21T00:12:43.145225Z")),
        ),
        ("summary_end_time >= '1677-09-21 00:12:43.145224'", None),
    ] {
        let condition = ParseSimpleExpr(
            &ctx,
            predicate,
            vec![WithInputSchemaAndNames(&schema, names.Shallow(), None)],
        )
        .unwrap();
        let predicates = SplitCNFItems(condition.as_ref());
        assert!(!predicates.is_empty(), "{predicate}");
        let mut extractor = StatementsSummaryExtractor::default();
        extractor.ExtractTimePredicates(&ctx, &schema, &names, &predicates);
        assert!(!extractor.SkipRequest, "{predicate}");
        assert_eq!(
            extractor
                .CoarseTimeRange
                .map(|range| (range.StartTime, range.EndTime)),
            expected.map(|(start, end)| (
                start.parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
                end.parse().unwrap()
            )),
            "{predicate}",
        );
    }
}
