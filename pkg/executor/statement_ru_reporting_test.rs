// Copyright 2026 AsterSQL.

use crate::statement_ru_reporting::{
    StatementRUComputeUnits, StatementRUEngine, StatementRUEngineResult, StatementRUFailureReason,
    StatementRUFullReport, StatementRUOperator, statement_ru_engine_result,
};
use astersql_resourcegroup::ruv2::model::{StmtUnits, default_weights};

#[test]
fn go_merge_195_engine_result_attributes_remote_scan_to_tikv() {
    let units = StmtUnits {
        cpu_work: 5.0,
        scan_bytes: 7.0,
        ..Default::default()
    };
    let compute = [
        StatementRUComputeUnits {
            cpu_work: 5.0,
            ..Default::default()
        },
        StatementRUComputeUnits::default(),
        StatementRUComputeUnits::default(),
    ];
    let mut weights = default_weights();
    weights.cpu_work = 2.0;
    weights.scan_byte = 3.0;
    assert_eq!(
        statement_ru_engine_result(units, compute, weights),
        StatementRUEngineResult {
            tidb: 10.0,
            tikv: 21.0,
            tiflash: 0.0,
        }
    );
}

#[test]
fn go_merge_195_engine_result_keeps_tiflash_work_in_its_engine() {
    let units = StmtUnits {
        cpu_work: 10.0,
        scan_bytes: 10.0,
        net_bytes: 6.0,
        cross_az_net_bytes: 1.0,
        join_output_rows: 4.0,
        ..Default::default()
    };
    let compute = [
        StatementRUComputeUnits {
            cpu_work: 2.0,
            ..Default::default()
        },
        StatementRUComputeUnits {
            cpu_work: 3.0,
            ..Default::default()
        },
        StatementRUComputeUnits {
            cpu_work: 5.0,
            join_output_rows: 1.0,
            scan_bytes: 4.0,
            net_bytes: 2.0,
            cross_az_net_bytes: 1.0,
            ..Default::default()
        },
    ];
    let mut weights = default_weights();
    weights.cross_az_net_byte = 2.0;
    assert_eq!(
        statement_ru_engine_result(units, compute, weights),
        StatementRUEngineResult {
            tidb: 5.0,
            tikv: 13.0,
            tiflash: 14.0,
        }
    );
}

#[test]
fn go_merge_195_full_report_splits_remote_units_only_for_non_tiflash() {
    let mut report = StatementRUFullReport::default();
    report.add_operator(
        StatementRUEngine::TiDB,
        StatementRUOperator::Reader,
        StmtUnits {
            cpu_work: 2.0,
            scan_bytes: 3.0,
            net_bytes: 4.0,
            ..Default::default()
        },
    );
    assert_eq!(
        report.matrix()[StatementRUEngine::TiDB as usize][StatementRUOperator::Reader as usize]
            .cpu_work,
        2.0
    );
    assert_eq!(
        report.matrix()[StatementRUEngine::TiDB as usize][StatementRUOperator::Reader as usize]
            .scan_bytes,
        0.0
    );
    assert_eq!(
        report.matrix()[StatementRUEngine::TiKV as usize][StatementRUOperator::Reader as usize]
            .scan_bytes,
        3.0
    );
    assert_eq!(
        report.matrix()[StatementRUEngine::TiKV as usize][StatementRUOperator::Reader as usize]
            .net_bytes,
        4.0
    );
    report.add_operator(
        StatementRUEngine::TiFlash,
        StatementRUOperator::Reader,
        StmtUnits {
            scan_bytes: 5.0,
            ..Default::default()
        },
    );
    assert_eq!(
        report.matrix()[StatementRUEngine::TiFlash as usize][StatementRUOperator::Reader as usize]
            .scan_bytes,
        5.0
    );
}

#[test]
fn go_merge_195_failure_status_matches_go_metric_labels() {
    use StatementRUFailureReason::*;
    assert_eq!(
        (Unsupported.status(), Unsupported.label()),
        ("skipped", "unsupported_plan")
    );
    assert_eq!(
        (Ineligible.status(), Ineligible.label()),
        ("skipped", "ineligible")
    );
    assert_eq!(
        (NotFinished.status(), NotFinished.label()),
        ("failed", "not_finished")
    );
    assert_eq!(
        (Invalid.status(), Invalid.label()),
        ("failed", "invalid_plan_or_evidence")
    );
    assert_eq!(
        (StatementError.status(), StatementError.label()),
        ("failed", "statement_error")
    );
    assert_eq!((Panic.status(), Panic.label()), ("failed", "panic"));
}

#[test]
fn go_merge_195_197_publish_snapshot_all_full_units() {
    use crate::statement_ru_result::*;
    use std::cell::RefCell;
    #[derive(Default)]
    struct Sink(RefCell<Vec<(String, String, String, f64)>>);
    impl StatementRUPublicationSink for Sink {
        fn consumption(&self, _: StatementRUEngineResult) {}
        fn results(&self, _: &StatementRUFinalizedSnapshot) {}
        fn unit(&self, engine: &str, operator: &str, unit: &str, value: f64) {
            self.0
                .borrow_mut()
                .push((engine.into(), operator.into(), unit.into(), value));
        }
        fn statement(&self, status: &str, reason: &str) {
            assert_eq!((status, reason), ("success", "incomplete"));
        }
        fn calibration(&self, _: StatementRUCalibrationState, _: StmtUnits) {}
    }
    let units = StmtUnits {
        cpu_work: 1.0,
        scan_bytes: 2.0,
        net_bytes: 3.0,
        cross_az_net_bytes: 4.0,
        frontend_compile_bytes: 5.0,
        hash_state_rows: 6.0,
        join_output_rows: 7.0,
        write_statement: 8.0,
        operator_num: 9.0,
        write_keys: 10.0,
        write_bytes: 11.0,
    };
    let mut report = StatementRUFullReport::default();
    report.add(
        StatementRUEngine::TiFlash,
        StatementRUOperator::CopTransport,
        units,
    );
    // Unseen entries and zero-valued seen entries must not emit unit metrics.
    report.add(
        StatementRUEngine::TiDB,
        StatementRUOperator::Wrapper,
        StmtUnits::default(),
    );
    let snapshot = StatementRUFinalizedSnapshot {
        units,
        result: Default::default(),
        engine_ru: Default::default(),
        report: Some(report),
        calibration_state: StatementRUCalibrationState::Incomplete,
        sql_type: "select".into(),
    };
    let sink = Sink::default();
    crate::statement_ru_reporting::publish_statement_ru_full_metrics(&sink, &snapshot);
    let labels = [
        "cpu_work",
        "scan_bytes",
        "net_bytes",
        "cross_az_net_bytes",
        "frontend_compile_bytes",
        "hash_state_rows",
        "join_output_rows",
        "write_statement",
        "operator_num",
        "write_keys",
        "write_bytes",
    ];
    assert_eq!(sink.0.borrow().len(), 11);
    for (index, (engine, operator, unit, value)) in sink.0.borrow().iter().enumerate() {
        assert_eq!(
            (engine.as_str(), operator.as_str(), unit.as_str(), *value),
            ("tiflash", "coprocessor", labels[index], (index + 1) as f64)
        );
    }
}

impl StatementRUFullReport {
    pub(crate) fn matrix(&self) -> [[StmtUnits; 23]; 3] {
        let mut matrix = [[StmtUnits::default(); 23]; 3];
        for entry in self.entries() {
            matrix[entry.engine as usize][entry.operator as usize] = entry.units;
        }
        matrix
    }
}

use crate::statement_ru_result::{
    StatementRUCalculationSetup, StatementRUCalculator, StatementRUFinalizedSnapshot,
    current_statement_ru_weights,
};

pub(crate) fn assert_conservation(snapshot: &StatementRUFinalizedSnapshot) {
    let weights = current_statement_ru_weights();
    let mut total = StmtUnits::default();
    let mut ru = [0.0; 3];
    for (engine, row) in snapshot
        .report
        .as_ref()
        .unwrap()
        .matrix()
        .into_iter()
        .enumerate()
    {
        for units in row {
            total = total.add(units);
            ru[engine] += astersql_resourcegroup::ruv2::model::calculate(units, weights)
                .unwrap()
                .total_ru;
        }
    }
    ru[2] *= crate::statement_ru_reporting::STATEMENT_RU_TIFLASH_MULTIPLIER;
    assert_eq!(total, snapshot.units);
    assert_eq!(
        ru,
        [
            snapshot.engine_ru.tidb,
            snapshot.engine_ru.tikv,
            snapshot.engine_ru.tiflash
        ]
    );
    assert!((ru.iter().sum::<f64>() - snapshot.result.total_ru).abs() < 1e-9);
}

#[test]
#[allow(non_snake_case)]
fn TestStatementRUFullReportFreeze() {
    use StatementRUEngine::{TiDB, TiKV};
    use StatementRUOperator::*;
    let full = |frontend_compile_bytes| {
        StatementRUCalculator::new(StatementRUCalculationSetup {
            full_report: true,
            frontend_compile_bytes,
        })
    };
    let ops = [Projection, Selection, Limit, Sort];
    let mut calc = full(11.0);
    for op in ops {
        calc.report
            .as_mut()
            .unwrap()
            .add(TiDB, op, Default::default());
    }
    calc.units.write_statement = 1.0;
    calc.units.write_keys = 7.0;
    let snapshot = calc.finalize().unwrap();
    let frozen = snapshot.report.as_ref().unwrap();
    assert_eq!(frozen.overflow.len(), 3);
    assert_eq!(frozen.overflow.capacity(), 3);
    assert_eq!(calc.report.as_ref().unwrap().overflow.capacity(), 0);
    assert_conservation(&snapshot);

    let mut calc = full(0.0);
    calc.report
        .as_mut()
        .unwrap()
        .add(TiDB, Frontend, Default::default());
    let work = StmtUnits {
        cpu_work: 1.0,
        ..Default::default()
    };
    for op in ops {
        calc.units = calc.units.add(work);
        calc.compute[0].cpu_work += 1.0;
        calc.report.as_mut().unwrap().add(TiDB, op, work);
    }
    assert_eq!(calc.report.as_ref().unwrap().overflow.len(), 1);
    let snapshot = calc.finalize().unwrap();
    let report = calc.report.as_mut().unwrap();
    report.add(TiDB, Sort, work);
    assert_eq!(report.matrix()[0][Sort as usize].cpu_work, 2.0);
    assert_eq!(
        snapshot.report.as_ref().unwrap().matrix()[0][Sort as usize].cpu_work,
        1.0
    );
    assert_conservation(&snapshot);

    let mut calc = full(11.0);
    let local = StmtUnits {
        cpu_work: 2.0,
        hash_state_rows: 3.0,
        join_output_rows: 5.0,
        operator_num: 7.0,
        ..Default::default()
    };
    let remote = StmtUnits {
        cpu_work: 13.0,
        hash_state_rows: 17.0,
        operator_num: 19.0,
        scan_bytes: 23.0,
        net_bytes: 29.0,
        ..Default::default()
    };
    for (engine, units) in [(TiDB, local), (TiKV, remote)] {
        calc.units = calc.units.add(units);
        calc.compute[engine as usize] = StatementRUComputeUnits {
            cpu_work: units.cpu_work,
            hash_state_rows: units.hash_state_rows,
            operator_num: units.operator_num,
            join_output_rows: units.join_output_rows,
            ..Default::default()
        };
        calc.report
            .as_mut()
            .unwrap()
            .add_operator(engine, HashAgg, units);
    }
    calc.units.write_statement = 1.0;
    calc.units.write_keys = 31.0;
    calc.units.write_bytes = 37.0;
    let first = calc.finalize().unwrap();
    let second = calc.finalize().unwrap();
    assert_eq!(first, second);
    let matrix = first.report.as_ref().unwrap().matrix();
    assert_eq!(matrix[0][Write as usize].write_statement, 1.0);
    assert_eq!(matrix[1][KVWrite as usize].write_keys, 31.0);
    assert_eq!(matrix[1][KVWrite as usize].write_bytes, 37.0);
    calc.report.as_mut().unwrap().add(TiDB, HashAgg, local);
    assert_eq!(first, second);
    assert_conservation(&first);
}

#[test]
#[allow(non_snake_case)]
fn TestStatementRUFullReportFreeze_collectors() {
    use crate::statement_ru_result::*;
    use astersql_metrics::compat_prometheus::{CounterOpts, CounterVec, NewCounterVec};
    use std::cell::Cell;
    struct Sink(CounterVec, Cell<u32>);
    impl StatementRUPublicationSink for Sink {
        fn consumption(&self, _: StatementRUEngineResult) {}
        fn results(&self, _: &StatementRUFinalizedSnapshot) {}
        fn unit_vector(&self) -> Option<CounterVec> {
            Some(self.0.clone())
        }
        fn unit(&self, _: &str, _: &str, _: &str, _: f64) {
            panic!("uncached unit")
        }
        fn statement(&self, status: &str, reason: &str) {
            assert_eq!(status, "success");
            if reason == "complete" {
                self.1.set(self.1.get() + 1);
            }
        }
        fn calibration(&self, _: StatementRUCalibrationState, _: StmtUnits) {}
    }
    let sink = || {
        Sink(
            NewCounterVec(
                CounterOpts {
                    Name: "ru_test",
                    Help: "RU units",
                    ..Default::default()
                },
                &["engine", "opclass", "unit"],
            ),
            Cell::new(0),
        )
    };
    let original = sink();
    let temporary = sink();
    let labels = &["tidb", "projection", "cpu_work"];
    let publish = crate::statement_ru_reporting::publish_statement_ru_full_metrics;
    let mut calc = StatementRUCalculator::new(StatementRUCalculationSetup {
        full_report: true,
        ..Default::default()
    });
    calc.report.as_mut().unwrap().add(
        StatementRUEngine::TiDB,
        StatementRUOperator::Projection,
        StmtUnits::default(),
    );
    let zero = calc.finalize().unwrap();
    calc.report.as_mut().unwrap().add(
        StatementRUEngine::TiDB,
        StatementRUOperator::Projection,
        StmtUnits {
            cpu_work: 3.0,
            ..Default::default()
        },
    );
    let mut snapshot = calc.finalize().unwrap();
    publish(&original, &snapshot);
    publish(&temporary, &zero);
    assert!(temporary.0.remove_label_values(labels).is_err());
    publish(&temporary, &snapshot);
    publish(&temporary, &zero);
    assert_eq!(temporary.0.with_label_values(labels).get(), 3.0);
    let counter = original.0.with_label_values(labels);
    let before = counter.get();
    assert_eq!(before, 3.0);
    snapshot.calibration_state = StatementRUCalibrationState::Complete;
    publish(&original, &snapshot);
    assert_eq!(counter.get(), before + 3.0);
    assert_eq!(original.1.get(), 1);
    assert_eq!(temporary.0.with_label_values(labels).get(), 3.0);
}
