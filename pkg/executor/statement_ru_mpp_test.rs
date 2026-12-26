// Copyright 2026 AsterSQL.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::statement_ru_plan_walk::{
    StatementRUOperatorResult, StatementRUOperatorState, collect_statement_ru_join_units,
    snapshot_statement_ru_runtime_evidence,
};
use crate::statement_ru_result::{StatementRUCalculationSetup, StatementRUCalculator};
use astersql_planner_core::FlattenTypedPhysicalPlan;
use astersql_planner_core_base as base;
use astersql_planner_core_operator_physicalop as physicalop;
use astersql_planner_planctx as planctx;
use astersql_resourcegroup::ruv2::model::StmtUnits;
use astersql_util_execdetails::execdetails::{self as execdetails, tipb};

struct MPPTestContext(
    AtomicI32,
    base::BuiltinFunctionUsageCounter,
    planctx::variable::SessionVars,
);

impl base::PlanContext for MPPTestContext {
    fn alloc_plan_id(&self) -> i32 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn ignore_explain_id_suffix(&self) -> bool {
        false
    }

    fn GetSessionVars(&self) -> &planctx::variable::SessionVars {
        &self.2
    }

    fn GetExprCtx(&self) -> &dyn planctx::exprctx::ExprContext {
        unreachable!()
    }

    fn GetRangerCtx(&self) -> &planctx::rangerctx::RangerContext<'_> {
        unreachable!()
    }

    fn GetNullRejectCheckExprCtx(&self) -> &dyn planctx::exprctx::ExprContext {
        unreachable!()
    }

    fn GetBuildPBCtx(&self) -> &base::BuildPBContext {
        unreachable!()
    }

    fn BuiltinFunctionUsageInc(&self, name: &str) {
        self.1.Inc(name)
    }
}

fn mpp_test_context() -> base::ContextRef {
    Arc::new(MPPTestContext(
        AtomicI32::new(0),
        base::BuiltinFunctionUsageCounter::default(),
        planctx::variable::SessionVars::default(),
    ))
}

fn mpp_hash_join(cross: bool) -> physicalop::PhysicalHashJoin {
    let context = mpp_test_context();
    let mut base_join = physicalop::BasePhysicalJoin::New(
        physicalop::PhysicalSchemaProducer::New(physicalop::NewBasePhysicalPlan(
            context, "HashJoin", 0,
        )),
        base::JoinType::InnerJoin,
    );
    base_join.OtherConditions = vec![Box::new(astersql_expression::Column::default()); 2];
    let mut join = physicalop::NewPhysicalHashJoin(base_join, 1, false);
    if !cross {
        let expr_context = astersql_expression_exprstatic::NewExprContext(Vec::new());
        let equal = astersql_expression::NewFunctionBase(
            &expr_context,
            astersql_expression::ast::EQ,
            *astersql_expression::types::NewFieldType(astersql_expression::mysql::TypeLonglong),
            vec![
                Box::new(astersql_expression::NewInt64Const(1)),
                Box::new(astersql_expression::NewInt64Const(1)),
            ],
        )
        .unwrap();
        join.EqualConditions = vec![equal.as_scalar_function().unwrap().clone_scalar()];
    }
    join
}

fn mpp_operator<'a>(
    join: &'a physicalop::PhysicalHashJoin,
) -> Vec<astersql_planner_core::TypedFlatOperator<'a>> {
    let mut tree = FlattenTypedPhysicalPlan(join).unwrap();
    tree[0].IsRoot = false;
    tree[0].StoreType = astersql_kv::StoreType::TiFlash;
    tree[0].ReqType = physicalop::ReadReqType::MPP;
    tree
}

#[test]
#[allow(non_snake_case)]
fn TestStatementRUMPPPublication() {
    let join = mpp_hash_join(false);
    let tree = mpp_operator(&join);
    let plan_id = tree[0].Origin.id();
    let stats = execdetails::NewRuntimeStatsColl(None);
    stats.RecordTiFlashExecutionSummaries(
        &[plan_id],
        &[Some(tipb::ExecutorExecutionSummary {
            ExecutorId: format!("HashJoin_{plan_id}"),
            NumProducedRows: Some(9),
            TiflashJoinStats: Some(tipb::TiFlashJoinStats {
                JoinedRows: Some(20),
            }),
            TiflashHashTableStats: Some(tipb::TiFlashHashTableStats {
                Size_: Some(8),
                SizeKind: tipb::TiFlashHashTableSizeKind::BuildRowCount,
            }),
            ..Default::default()
        })],
    );
    let evidence =
        snapshot_statement_ru_runtime_evidence(Some(&stats), &[plan_id], None, None, None);
    assert_eq!(evidence.plans[0].tiflash.unwrap().JoinedRows, 20);

    let children = [
        StatementRUOperatorResult {
            state: StatementRUOperatorState::Complete,
            output_rows: 5,
        },
        StatementRUOperatorResult {
            state: StatementRUOperatorState::Complete,
            output_rows: 14,
        },
    ];
    let mut calculator = StatementRUCalculator::new(StatementRUCalculationSetup::default());
    assert_eq!(
        collect_statement_ru_join_units(
            &tree[0],
            &children,
            Some(&evidence.plans[0]),
            true,
            &mut calculator,
        ),
        StatementRUOperatorState::Complete
    );
    assert_eq!(
        calculator.units,
        StmtUnits {
            cpu_work: 19.0 + 20.0 * 2.0,
            join_output_rows: 20.0,
            hash_state_rows: 8.0,
            ..Default::default()
        }
    );
}

#[test]
#[allow(non_snake_case)]
fn TestStatementRUMPPJoinRows() {
    let cases: [(&str, &[Option<u64>], f64); 5] = [
        ("no summaries", &[], 0.0),
        ("legacy or interrupted", &[None], 0.0),
        ("zero", &[Some(0)], 0.0),
        ("multiple tasks", &[Some(20), Some(20)], 40.0),
        ("partial", &[None, Some(20), None], 20.0),
    ];
    for cross in [false, true] {
        for (name, reports, want) in cases {
            let join = mpp_hash_join(cross);
            let tree = mpp_operator(&join);
            let plan_id = tree[0].Origin.id();
            let stats = execdetails::NewRuntimeStatsColl(None);
            for rows in reports {
                stats.RecordTiFlashExecutionSummaries(
                    &[plan_id],
                    &[Some(tipb::ExecutorExecutionSummary {
                        ExecutorId: format!("HashJoin_{plan_id}"),
                        TiflashJoinStats: rows.map(|rows| tipb::TiFlashJoinStats {
                            JoinedRows: Some(rows),
                        }),
                        TiflashHashTableStats: (!cross).then_some(tipb::TiFlashHashTableStats {
                            Size_: Some(8),
                            SizeKind: tipb::TiFlashHashTableSizeKind::BuildRowCount,
                        }),
                        ..Default::default()
                    })],
                );
            }
            let evidence =
                snapshot_statement_ru_runtime_evidence(Some(&stats), &[plan_id], None, None, None);
            let children = [
                StatementRUOperatorResult {
                    state: StatementRUOperatorState::Complete,
                    output_rows: 5,
                },
                StatementRUOperatorResult {
                    state: StatementRUOperatorState::Complete,
                    output_rows: 14,
                },
            ];
            let mut calculator = StatementRUCalculator::new(StatementRUCalculationSetup::default());
            assert_eq!(
                collect_statement_ru_join_units(
                    &tree[0],
                    &children,
                    evidence.plans.first(),
                    true,
                    &mut calculator,
                ),
                StatementRUOperatorState::Complete,
                "cross={cross}/{name}"
            );
            assert_eq!(
                calculator.units,
                StmtUnits {
                    cpu_work: if cross { want * 2.0 } else { 19.0 + want * 2.0 },
                    join_output_rows: want,
                    hash_state_rows: if cross {
                        0.0
                    } else {
                        reports.len() as f64 * 8.0
                    },
                    ..Default::default()
                },
                "cross={cross}/{name}"
            );

            let mut missing = StatementRUCalculator::new(StatementRUCalculationSetup::default());
            assert_eq!(
                collect_statement_ru_join_units(&tree[0], &children, None, true, &mut missing),
                StatementRUOperatorState::Complete,
                "cross={cross}/{name}/missing"
            );
            assert_eq!(
                missing.units,
                StmtUnits {
                    cpu_work: if cross { 0.0 } else { 19.0 },
                    ..Default::default()
                },
                "cross={cross}/{name}/missing"
            );
        }
    }
}

#[test]
#[allow(non_snake_case)]
fn TestStatementRUMPPUnits() {
    use crate::statement_ru_plan_walk::calculate_statement_ru_plan;
    use base::PhysicalPlan as _;
    let context = mpp_test_context();
    let mut sort = physicalop::PhysicalSort::New(context.clone());
    sort.set_children(vec![Box::new(physicalop::PhysicalTableScan::New(
        context.clone(),
    ))]);
    let mut sender = physicalop::PhysicalExchangeSender::New(context.clone());
    sender.set_children(vec![Box::new(sort)]);
    let mut reader = physicalop::PhysicalTableReader::New(context);
    reader.StoreType = astersql_kv::StoreType::TiFlash;
    reader.ReadReqType = physicalop::ReadReqType::MPP;
    reader.TablePlan = Some(Box::new(sender));
    let tree = FlattenTypedPhysicalPlan(&reader).unwrap();
    let ids: Vec<_> = tree.iter().map(|op| op.Origin.id()).collect();
    for bytes in [0, 300] {
        let calculate = |columnar: bool| {
            let stats = execdetails::NewRuntimeStatsColl(None);
            stats.RecordTiFlashExecutionSummaries(
                &ids,
                &[Some(tipb::ExecutorExecutionSummary {
                    ExecutorId: format!("TableScan_{}", ids[3]),
                    NumProducedRows: Some(200),
                    TiflashScanContext: (!columnar).then_some(tipb::TiFlashScanContext {
                        UserReadBytes: Some(bytes),
                    }),
                    ColumnarScanContext: columnar.then_some(tipb::ColumnarScanContext {
                        UserReadBytes: Some(bytes),
                        ..Default::default()
                    }),
                    ..Default::default()
                })],
            );
            let evidence =
                snapshot_statement_ru_runtime_evidence(Some(&stats), &ids, None, None, None);
            let mut calc = StatementRUCalculator::new(StatementRUCalculationSetup {
                full_report: true,
                ..Default::default()
            });
            assert_eq!(
                calculate_statement_ru_plan(&tree, 0, &evidence, &mut calc).state,
                StatementRUOperatorState::Complete
            );
            calc.finalize().unwrap()
        };
        let expected = calculate(false);
        let actual = calculate(true);
        assert_eq!(actual.units, expected.units);
        assert_eq!(actual.engine_ru, expected.engine_ru);
        let matrix = actual.report.as_ref().unwrap().matrix();
        assert_eq!(matrix, expected.report.unwrap().matrix());
        assert_eq!(
            matrix
                .into_iter()
                .flatten()
                .fold(StmtUnits::default(), StmtUnits::add),
            actual.units
        );
        assert_eq!(actual.units.scan_bytes, bytes as f64);
        assert_eq!(
            actual.calibration_state,
            crate::statement_ru_result::StatementRUCalibrationState::Incomplete
        );
    }
}
