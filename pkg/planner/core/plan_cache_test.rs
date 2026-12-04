// Copyright 2026 AsterSQL.

use crate::{Datum, PlanCacheParamMarker, PlanCacheStmt, SetParameterValuesIntoSCtx, ast};
use std::collections::HashSet;

#[test]
fn set_parameter_values_updates_each_marker_datum_in_order() {
    let mut statement = PlanCacheStmt::<()>::new(
        ast::misc::Prepared::default(),
        "select * from t where a = ? and b = ?",
    );
    statement.Params = vec![
        PlanCacheParamMarker {
            offset: 26,
            ..Default::default()
        },
        PlanCacheParamMarker {
            offset: 36,
            ..Default::default()
        },
    ];

    SetParameterValuesIntoSCtx(
        &mut statement,
        vec![Datum::Int(7), Datum::String("aster".to_owned())],
    )
    .unwrap();

    assert_eq!(statement.Params[0].datum, Some(Datum::Int(7)));
    assert_eq!(
        statement.Params[1].datum,
        Some(Datum::String("aster".to_owned()))
    );
    assert!(statement.Params.iter().all(|marker| marker.in_execute));
}

#[test]
fn wrong_parameter_count_does_not_partially_mutate_markers() {
    let mut statement = PlanCacheStmt::<()>::new(
        ast::misc::Prepared::default(),
        "select * from t where a = ? and b = ?",
    );
    statement.Params = vec![
        PlanCacheParamMarker::default(),
        PlanCacheParamMarker::default(),
    ];

    assert!(SetParameterValuesIntoSCtx(&mut statement, vec![Datum::Int(7)]).is_err());
    assert!(
        statement
            .Params
            .iter()
            .all(|marker| { !marker.in_execute && marker.datum.is_none() })
    );
}

#[test]
fn test_get_plan_from_plan_cache_commit_c96e91d() {
    use crate::{
        NewInstancePlanCache, NewLRUPlanCache, NewPlanCacheKey, NewPlanCacheValue,
        PlanCacheKeyContext, PlanCacheValueBuildInfo, RestoreCachedLockTargets,
    };
    use physicalop_dependency::CachedPlan;
    use stmtctx_dependency::NewStmtCtx;

    let physical = crate::main_test::optimize_query_for_test("select 1").unwrap();
    let snapshot = CachedPlan::try_capture(physical.as_ref()).unwrap();
    let mut statement = PlanCacheStmt::<()>::new(ast::misc::Prepared::default(), "select 1");
    statement.SchemaVersion = 1;
    let key = NewPlanCacheKey(&PlanCacheKeyContext::default(), &statement)
        .unwrap()
        .key
        .unwrap();
    let build = |ids| {
        NewPlanCacheValue(
            &statement,
            &key,
            "",
            snapshot.clone(),
            physical.output_names(),
            &[],
            &hint_dependency::StmtHints::default(),
            PlanCacheValueBuildInfo {
                lock_table_ids: ids,
                ..Default::default()
            },
        )
    };

    let left = HashSet::from([11]);
    let right = HashSet::from([22]);
    let session = NewLRUPlanCache(8, 0.0, 0);
    let instance = NewInstancePlanCache(1_000_000, 2_000_000);
    for (name, ids) in [("left", &left), ("right", &right), ("all", &HashSet::new())] {
        session.Put(name.to_owned(), build(ids.clone()));
        assert!(instance.Put(name.to_owned(), build(ids.clone())));
    }
    assert!(build(left.clone()).MemoryUsage() > build(HashSet::new()).MemoryUsage());

    let first = NewStmtCtx();
    let second = NewStmtCtx();
    for _ in 0..3 {
        for (name, expected) in [("left", &left), ("right", &right), ("all", &HashSet::new())] {
            first.SetLogicalPlanLockTableIDs(HashSet::from([99]));
            RestoreCachedLockTargets(&first, &session.Get(name, &[]).unwrap());
            assert_eq!(&first.LogicalPlanLockTableIDs(), expected);

            let shared = instance.Get(name, &[]).unwrap();
            RestoreCachedLockTargets(&first, &shared);
            first.InsertLogicalPlanLockTableID(99);
            RestoreCachedLockTargets(&second, &shared);
            assert_eq!(&second.LogicalPlanLockTableIDs(), expected);
        }
    }
}
