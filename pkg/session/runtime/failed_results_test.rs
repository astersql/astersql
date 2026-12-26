// Copyright 2026 AsterSQL.

use super::{ConcreteSession, ConcreteSystemContext, cleanup, query, sys};
use crate::runtime::ConcreteRecordSet;
use crate::runtime::scan_adapter_runtime_test::{STATEMENT_RU_POST_COMPILE, STATEMENT_RU_POST_RUN};
use sys::SessionContext as _;

thread_local! {
    static CLOSE_ERRORS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(in crate::runtime) fn observe_failed_close(
    result: &mut ConcreteRecordSet,
    error: &crate::SessionError,
) {
    assert_eq!(
        result.next_row().unwrap_err().to_string(),
        "record set is closed"
    );
    CLOSE_ERRORS.with(|errors| errors.borrow_mut().push(error.to_string()));
}

#[test]
fn test_execute_closes_failed_results() {
    let (domain, setup) = crate::runtime::CreateAnalyzeSession().unwrap();
    setup
        .execute("create table t(id int primary key, v int)")
        .unwrap();
    setup.execute("insert into t values (1, 1)").unwrap();
    drop(setup);
    let worker_domain = domain.clone();
    let mut context = ConcreteSystemContext {
        id: 205,
        worker: sys::ThreadBoundSession::new(
            move || Ok(ConcreteSession::new(worker_domain)),
            cleanup,
        )
        .unwrap(),
    };
    context.on_became_owner().unwrap();
    context
        .worker
        .call(|session| {
            query(
                session,
                "prepare point_read from 'select v from t where id = ?'",
            )?;
            query(session, "set @id = 1")?;
            assert_eq!(query(session, "execute point_read using @id")?, [["1"]]);
            Ok(())
        })
        .unwrap();

    for (sql, expected, opened) in [
        (
            "select v from t",
            "statement RU result-set test error",
            true,
        ),
        (
            "explain analyze update t set v = 2 where id = 1",
            "statement RU result-set test error",
            true,
        ),
        (
            "execute point_read using @id",
            "statement RU PointGet test error",
            false,
        ),
        ("select v from t", "Query execution was interrupted", true),
    ] {
        for internal in [true, false] {
            context
                .worker
                .call(move |session| {
                    if opened {
                        let killer = session.cancellation_handle();
                        STATEMENT_RU_POST_RUN.with(|hook| {
                            *hook.borrow_mut() = Some(Box::new(move || {
                                if expected == "Query execution was interrupted" {
                                    killer.SendKillSignal(
                                        astersql_util_sqlkiller::sqlkiller::QueryInterrupted,
                                    );
                                    return Err(crate::SessionError::new("context canceled"));
                                }
                                Err(crate::SessionError::new(expected))
                            }));
                        });
                    } else {
                        STATEMENT_RU_POST_COMPILE.with(|hook| {
                            *hook.borrow_mut() =
                                Some(Box::new(move |_| Err(crate::SessionError::new(expected))));
                        });
                    }
                    Ok(())
                })
                .unwrap();
            let result = if internal {
                context.execute_internal(sql, &[])
            } else {
                let stmt = context.parse_with_params(sql, &[]).unwrap();
                context.execute_statement(stmt.as_ref())
            };
            let error = result
                .err()
                .expect("failed execution must return no result")
                .to_string();
            assert!(error.contains(expected), "{sql}: {error}");
            let errors = context
                .worker
                .call(|session| {
                    STATEMENT_RU_POST_RUN.with(|hook| *hook.borrow_mut() = None);
                    STATEMENT_RU_POST_COMPILE.with(|hook| *hook.borrow_mut() = None);
                    session.cancellation_handle().Reset();
                    Ok(CLOSE_ERRORS.with(|errors| errors.take()))
                })
                .unwrap();
            assert_eq!(errors, if opened { vec![error] } else { vec![] });
            assert!(!context.has_pending_transaction());
            let rows = context.execute_internal("select v from t", &[]).unwrap();
            assert_eq!(*rows.downcast::<Vec<Vec<String>>>().unwrap(), [["1"]]);
        }
    }
    context
        .execute_internal("explain analyze update t set v = 2 where id = 1", &[])
        .unwrap();
    let rows = context.execute_internal("select v from t", &[]).unwrap();
    assert_eq!(*rows.downcast::<Vec<Vec<String>>>().unwrap(), [["2"]]);
    context.close();
    domain.close();
}
