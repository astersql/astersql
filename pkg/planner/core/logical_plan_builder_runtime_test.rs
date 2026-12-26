// Copyright 2026 AsterSQL.

use crate::main_test::logical_optimize_default_for_test;
use expression_dependency as expression;
use logicalop::LogicalPlan as _;
use logicalop_dependency as logicalop;

fn contains_join(plan: &logicalop::LogicalPlanRef, join_type: logicalop::JoinType) -> bool {
    plan.as_any()
        .downcast_ref::<logicalop::LogicalJoin>()
        .is_some_and(|join| join.JoinType == join_type)
        || plan
            .Children()
            .iter()
            .any(|child| contains_join(child, join_type))
}

#[test]
fn intersect_and_except_build_like_go_set_operators() {
    for (sql, join_type) in [
        ("select 1 intersect select 1", logicalop::JoinType::SemiJoin),
        (
            "select 1 except select 2",
            logicalop::JoinType::AntiSemiJoin,
        ),
        (
            "select 1 union all select 2 intersect select 2 except select 3",
            logicalop::JoinType::AntiSemiJoin,
        ),
    ] {
        let (_, logical) = logical_optimize_default_for_test(sql)
            .unwrap_or_else(|error| panic!("{sql} must build successfully: {error}"));
        assert!(contains_join(&logical, join_type), "wrong plan for {sql}");
    }
}

#[test]
fn unsupported_all_variants_keep_go_errors() {
    for (sql, operator) in [
        ("select 1 intersect all select 1", "INTERSECT ALL"),
        ("select 1 except all select 1", "EXCEPT ALL"),
    ] {
        let error = logical_optimize_default_for_test(sql)
            .err()
            .unwrap_or_else(|| panic!("{sql} must be rejected"));
        assert!(
            error.contains(operator),
            "unexpected {operator} error: {error}"
        );
    }
}

#[test]
fn test_build_projection_field_commit_787e9e1() {
    use crate::main_test::build_logical_for_test;

    for (sql, expected) in [
        ("select concat('A', 'B')", expression::ASCII),
        (
            "select concat('A', 'B'), count(*) from t",
            expression::ASCII,
        ),
        (
            "select concat('A', 'B'), row_number() over () from t",
            expression::ASCII,
        ),
        ("select cast('{}' as json)", expression::UNICODE),
    ] {
        let (_, logical) = build_logical_for_test(sql)
            .unwrap_or_else(|error| panic!("{sql} must build successfully: {error}"));
        assert_eq!(
            logical.Schema().Columns[0].Repertoire(),
            expected,
            "projected result must preserve the Go repertoire rule for {sql}",
        );
    }
}

#[test]
fn raw_import_job_schema_and_classic_gate() {
    let result = crate::main_test::build_logical_for_test("show raw import job 42");
    if !config_kerneltype_dependency::IsNextGen() {
        assert!(
            result
                .err()
                .unwrap()
                .contains("SHOW RAW IMPORT JOB(S) in classic kernel")
        );
        return;
    }
    let (_, plan) = result.unwrap();
    let show = plan
        .as_any()
        .downcast_ref::<logicalop::LogicalShow>()
        .unwrap();
    assert!(show.ShowContents.RawImportJob);
    assert_eq!(show.ShowContents.ImportJobID, Some(42));
    assert_eq!(plan.Schema().Columns.len(), 3);
    let names = plan.OutputNames();
    for (i, name) in ["Job_ID", "Group_Key", "Raw_Stats"].iter().enumerate() {
        assert_eq!(names.0[i].as_ref().unwrap().ColName.O, *name);
    }
    assert!(
        crate::main_test::build_logical_for_test("show raw import jobs where group_key = 'g'")
            .is_ok()
    );
}
