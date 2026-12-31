// Copyright 2026 AsterSQL.

use super::*;

#[test]
fn deadlock_history_retains_ten_complete_events() {
    RUNTIME_DEADLOCK_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();

    let mut state = RuntimeRowLockState::default();
    state.wait_for.insert(1, 2);
    state.wait_for.insert(2, 1);
    for _ in 0..11 {
        record_runtime_deadlock(&state, 1);
    }

    let history = RUNTIME_DEADLOCK_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let event_count = history
        .iter()
        .map(|record| record.deadlock_id)
        .collect::<std::collections::HashSet<_>>()
        .len();
    assert_eq!(event_count, 10);
    assert_eq!(history.len(), 20, "both wait edges must remain per event");
    drop(history);
    RUNTIME_DEADLOCK_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

#[test]
fn pg_xid_allocator_monotonic_retry_reload_and_exhaustion_boundary() {
    let (domain, native) = CreateAnalyzeSession().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let session = ConcreteSession::new_with_dialect(domain.clone(), ast::SqlDialect::PostgreSQL);
        assert_eq!(session.pg_current_xid(), None);
        assert_eq!(session.pg_xid_current_count().unwrap(), 2);

        // Read-only explicit transaction does not allocate a PG XID.
        session.execute("BEGIN").unwrap();
        session.execute("SELECT 1").unwrap();
        assert_eq!(session.pg_current_xid(), None);
        assert_eq!(session.pg_xid_current_count().unwrap(), 2);
        session.execute("ROLLBACK").unwrap();

        // Explicit transaction holds one stable XID across repeated requests.
        session.execute("BEGIN").unwrap();
        let first = session.pg_transaction_xid().unwrap();
        assert_eq!(first, 3);
        assert_eq!(session.pg_current_xid(), Some(first));
        assert_eq!(session.pg_transaction_xid().unwrap(), first);
        session.execute("COMMIT").unwrap();
        assert_eq!(session.pg_current_xid(), None);
        assert_eq!(session.pg_xid_current_count().unwrap(), first);

        // Rollback allows an XID hole and never recycles the allocated identity.
        session.execute("BEGIN").unwrap();
        let aborted = session.pg_transaction_xid().unwrap();
        assert_eq!(aborted, first + 1);
        session.execute("ROLLBACK").unwrap();
        assert_eq!(session.pg_current_xid(), None);
        assert_eq!(session.pg_xid_current_count().unwrap(), aborted);

        // Failed allocation publishes nothing; retry re-reads durable state and publishes once.
        let no_retry =
            astersql_testkit_testfailpoint::enable("mockCommitErrorInNewTxn", "return(no_retry)");
        assert!(session.pg_allocate_xid().is_err());
        drop(no_retry);
        assert_eq!(session.pg_xid_current_count().unwrap(), aborted);

        let retry_once =
            astersql_testkit_testfailpoint::enable("mockCommitErrorInNewTxn", "return(retry_once)");
        let retried = session.pg_allocate_xid().unwrap();
        drop(retry_once);
        assert_eq!(retried, aborted + 1);
        assert_eq!(session.pg_xid_current_count().unwrap(), retried);

        // Reloading Domain over the same storage preserves monotonic allocation without reuse.
        let storage = domain.storage_handle();
        let reloaded_domain = Arc::new(Domain::new_with_storage_handle(
            storage,
            Arc::new(KvInfoSchemaLoader::new()),
            DomainConfig::default(),
        ));
        reloaded_domain.reload().unwrap();
        let reloaded_session =
            ConcreteSession::new_with_dialect(reloaded_domain.clone(), ast::SqlDialect::PostgreSQL);
        assert_eq!(reloaded_session.pg_xid_current_count().unwrap(), retried);
        let after_reload = reloaded_session.pg_transaction_xid().unwrap();
        assert_eq!(after_reload, retried + 1);

        // Boundary fixture rejects invalid seeds (< 2), permits u32::MAX, and refuses wraparound.
        assert!(reloaded_session.pg_seed_xid_counter_for_test(0).is_err());
        assert!(reloaded_session.pg_seed_xid_counter_for_test(1).is_err());
        reloaded_session
            .pg_seed_xid_counter_for_test(u32::MAX - 1)
            .unwrap();
        assert_eq!(
            reloaded_session.pg_xid_current_count().unwrap(),
            u32::MAX - 1
        );
        assert_eq!(reloaded_session.pg_allocate_xid().unwrap(), u32::MAX);
        let exhausted = reloaded_session.pg_allocate_xid().unwrap_err();
        assert!(
            exhausted.to_string().contains("54000"),
            "expected SQLSTATE 54000 on XID exhaustion, got: {exhausted}"
        );
        assert_eq!(reloaded_session.pg_xid_current_count().unwrap(), u32::MAX);

        // Resetting fixture back to initial pre-allocation state (2) restores next XID = 3.
        reloaded_session.pg_seed_xid_counter_for_test(2).unwrap();
        assert_eq!(reloaded_session.pg_xid_current_count().unwrap(), 2);
        assert_eq!(reloaded_session.pg_allocate_xid().unwrap(), 3);

        drop(reloaded_session);
        reloaded_domain.close();
        drop(session);
    }));
    drop(native);
    domain.close();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
