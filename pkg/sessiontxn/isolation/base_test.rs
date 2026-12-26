// Copyright 2026 AsterSQL.

use crate::main_test::{MockRuntime, TestStatement};
use crate::*;

#[test]
fn base_statement_hooks_match_go_side_effects() {
    let mut session = SessionState::default();
    session.txn.flushed_stmt_lock_cache = true;
    let (runtime, _) = MockRuntime::new(session, &[]);
    let mut provider =
        BaseTxnContextProvider::new(Box::new(runtime), IsolationLevel::Optimistic, false, false);

    provider
        .OnStmtStart(
            RuntimeContext {
                request_id: "start".into(),
                cancelled: false,
            },
            &TestStatement(true),
        )
        .unwrap();
    assert_eq!(provider.context.request_id, "start");
    assert!(provider.runtime.session().txn.flushed_stmt_lock_cache);

    provider
        .OnStmtCommit(RuntimeContext {
            request_id: "commit".into(),
            cancelled: false,
        })
        .unwrap();
    assert_eq!(provider.context.request_id, "start");

    provider
        .OnStmtRollback(
            RuntimeContext {
                request_id: "rollback".into(),
                cancelled: false,
            },
            false,
        )
        .unwrap();
    assert_eq!(provider.context.request_id, "start");
}

#[test]
fn test_on_initialize_commit_fd41804() {
    let session = SessionState {
        restricted_sql: true,
        request_source_type: "TTL".into(),
        enable_async_commit: true,
        enable_one_pc: true,
        table_delta_ids: vec![20, 10, 30],
        temporary_table_ids: vec![30],
        retry_limit: 2,
        ..Default::default()
    };
    let (runtime, _) = MockRuntime::new(session, &[100]);
    let mut provider =
        BaseTxnContextProvider::new(Box::new(runtime), IsolationLevel::Optimistic, false, false);
    provider
        .OnInitialize(RuntimeContext::default(), EnterNewTxnType::BeforeStmt)
        .unwrap();
    let session = provider.runtime.session_mut();
    assert_eq!(session.txn.mdl_request_source, (true, "TTL".into()));
    session.txn.skipped_mdl_tables.insert(30, true);
    let options = provider.SetOptionsBeforeCommit(false).unwrap();
    assert!(options.enable_async_commit && options.enable_one_pc);
    let session = provider.runtime.session_mut();
    session.txn.skipped_mdl_tables.clear();
    session.txn.skipped_mdl_tables.insert(10, false);
    assert!(IsOptimisticTxnRetryable(
        session,
        EnterNewTxnType::WithBeginStmt
    ));
    session.txn.skipped_mdl_tables.insert(11, true);
    assert!(!IsOptimisticTxnRetryable(
        session,
        EnterNewTxnType::WithBeginStmt
    ));
    let options = provider.SetOptionsBeforeCommit(false).unwrap();
    assert!(options.check_schema_by_delta);
    assert_eq!(options.related_physical_table_ids, [20, 10, 11]);
    assert_eq!(options.skipped_mdl_table_ids, [10, 11]);
    assert!(!options.enable_async_commit && !options.enable_one_pc);
}
