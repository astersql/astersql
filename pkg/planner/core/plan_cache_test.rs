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

#[test]
fn test_plan_cache_preprocess_commit_87d45a1() {
    use crate::{PlanCacheTable, planCachePreprocess};
    let table = |name: &str, id, revision| PlanCacheTable {
        database: ast::NewCIStr("db"),
        name: ast::NewCIStr(name),
        id,
        revision,
        ..Default::default()
    };
    let mut stmt = PlanCacheStmt::default();
    stmt.SetDBNameAndTbls(
        vec![ast::NewCIStr("db"); 2],
        vec![ast::NewCIStr("a"), ast::NewCIStr("b")],
        vec![table("a", 1, 7), table("b", 2, 7)],
    );
    stmt.RelateVersion.extend([(1, 7), (2, 7), (3, 9)]);
    stmt.PointGet.CacheExecutor(());
    stmt.PointGet.CacheColumnInfos(vec![()]);
    let resolve = |db: &ast::CIStr, name: &ast::CIStr| {
        assert_eq!(db.L, "db");
        Ok(match name.L.as_str() {
            "a" => table("a", 2, 7),
            "b" => table("b", 1, 7),
            _ => panic!("lost prepare-time name"),
        })
    };
    assert!(planCachePreprocess(&mut stmt, resolve, Some).unwrap());
    assert_eq!(
        stmt.RelateVersion,
        std::collections::HashMap::from([(2, 7), (1, 7)])
    );
    assert_eq!(stmt.Tbls()[0].id, 2);
    assert!(stmt.PointGet.TakeExecutor().is_none());
    assert!(stmt.PointGet.TakeColumnInfos().is_none());
    assert!(!planCachePreprocess(&mut stmt, resolve, Some).unwrap());

    assert!(
        planCachePreprocess(&mut stmt, resolve, |mut t| {
            t.revision += 1;
            Some(t)
        })
        .unwrap()
    );
    assert_eq!(
        stmt.RelateVersion,
        std::collections::HashMap::from([(2, 8), (1, 8)])
    );
    assert!(planCachePreprocess(&mut stmt, resolve, |t| (t.id != 2).then_some(t)).unwrap());
    assert_eq!(
        stmt.RelateVersion,
        std::collections::HashMap::from([(2, u64::MAX), (1, 7)])
    );
    assert_eq!(stmt.Tbls()[0].revision, 8);
    let err = planCachePreprocess(&mut stmt, |_, _| Err("missing".into()), Some).unwrap_err();
    assert_eq!(err.message, "Schema change caused error: missing");
    assert!(stmt.RelateVersion.is_empty());
}

#[test]
fn test_plan_cache_preprocess_commit_40c5806() {
    use crate::{NewPlanCacheKey, PlanCacheKeyContext, PlanCacheTable, planCachePreprocess};
    let table = PlanCacheTable {
        database: ast::NewCIStr("db"),
        name: ast::NewCIStr("t"),
        id: 7,
        revision: 3,
        ..Default::default()
    };
    let mut stmt = PlanCacheStmt::new(ast::misc::Prepared::default(), "select * from t");
    stmt.SetDBNameAndTbls(
        vec![table.database.clone()],
        vec![table.name.clone()],
        vec![table.clone()],
    );
    stmt.StmtCacheable = true;
    stmt.SchemaVersion = 10;
    let key = |stmt: &PlanCacheStmt| {
        NewPlanCacheKey(&PlanCacheKeyContext::default(), stmt)
            .unwrap()
            .key
            .unwrap()
    };
    planCachePreprocess(&mut stmt, |_, _| Ok(table.clone()), Some).unwrap();
    let refresh = |stmt: &mut PlanCacheStmt, revision| {
        crate::planCacheSnapshotVersions(stmt, true, true, true, |db, t| {
            assert_eq!(db.L, "db");
            assert_eq!(t.revision, 3);
            Some((t.id, revision))
        });
    };
    let global = key(&stmt);
    refresh(&mut stmt, 1);
    let first = key(&stmt);
    assert_ne!(first, global);
    stmt.SchemaVersion += 1;
    assert_eq!(first, key(&stmt));

    refresh(&mut stmt, 2);
    assert_ne!(first, key(&stmt));
    stmt.SchemaVersion = 10;
    for (enabled, rr, read_only, locking, cacheable) in [
        (false, true, true, false, true),
        (true, false, true, false, true),
        (true, true, false, false, true),
        (true, true, true, true, true),
        (true, true, true, false, false),
    ] {
        refresh(&mut stmt, 1);
        stmt.ForUpdateRead = locking;
        stmt.StmtCacheable = cacheable;
        crate::planCacheSnapshotVersions(&mut stmt, enabled, rr, read_only, |_, _| {
            panic!("ineligible")
        });
        assert_eq!(global, key(&stmt));
        stmt.ForUpdateRead = false;
        stmt.StmtCacheable = true;
    }
    for original in [None, Some((8, 1))] {
        refresh(&mut stmt, 1);
        crate::planCacheSnapshotVersions(&mut stmt, true, true, true, |_, _| original);
        assert_eq!(global, key(&stmt));
    }
    refresh(&mut stmt, 1);
    planCachePreprocess(&mut stmt, |_, _| Ok(table.clone()), |_| None).unwrap();
    refresh(&mut stmt, 1);
    assert!(stmt.snapshot_version.is_none());
    assert!(stmt.MetadataLockFailed());
    planCachePreprocess(&mut stmt, |_, _| Ok(table.clone()), Some).unwrap();
    refresh(&mut stmt, 1);
    assert_eq!(first, key(&stmt));
}

#[test]
fn test_get_plan_from_plan_cache_commit_032f17c() {
    let mut stmt = PlanCacheStmt::default();
    stmt.SetDBNameAndTbls(
        vec![ast::NewCIStr("test")],
        vec![ast::NewCIStr("t")],
        vec![crate::PlanCacheTable::default()],
    );
    stmt.PointGet.CacheExecutor(());
    let check = |allowed| {
        crate::CheckCachedSelectPrivileges(&stmt, |db, table| {
            assert_eq!((db, table), ("test", "t"));
            if allowed { Ok(()) } else { Err(1142) }
        })
    };
    assert_eq!(check(true), Ok(()));
    assert_eq!(check(false), Err(1142));
    assert_eq!(check(true), Ok(()));
    assert_eq!(stmt.PointGet.TakeExecutor(), Some(()));
    assert_eq!(check(false), Err(1142));
}

#[test]
fn masking_checks_are_accounted_in_plan_cache() {
    let mut value = crate::NewPlanCacheValueForTest(10);
    let base = crate::NewPlanCacheValueForTest(10).MemoryUsage();
    value.masking_policy_checks = vec![stmtctx_dependency::MaskingPolicyCheck::default(); 4];
    assert!(
        value.MemoryUsage()
            >= base + 4 * std::mem::size_of::<stmtctx_dependency::MaskingPolicyCheck>() as i64
    );
}
