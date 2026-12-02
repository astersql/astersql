// Copyright 2026 AsterSQL.

use astersql_session::runtime::{ConcreteSession, CreateAnalyzeSession};

#[test]
fn test_plan_replayer_capture_commit_40a24ee() {
    let (domain, session) = CreateAnalyzeSession().expect("bootstrap plan replayer system tables");
    for (sql, expected) in [
        (
            "PLAN REPLAYER CAPTURE '' '*'",
            "invalid SQL digest: expected a non-empty hexadecimal string of at most 128 characters",
        ),
        (
            "PLAN REPLAYER CAPTURE REMOVE 'aB09' 'nothex'",
            "invalid plan digest: expected a non-empty hexadecimal string of at most 128 characters or '*'",
        ),
    ] {
        let error = session.execute(sql).err().expect("reject invalid digest");
        assert_eq!(error.to_string(), expected);
    }

    let registered_sql =
        "SELECT sql_digest, plan_digest FROM mysql.plan_replayer_task ORDER BY plan_digest";
    let registered = || {
        let mut records = session.execute(registered_sql).unwrap().remove(0);
        let mut rows = Vec::new();
        while let Some(row) = records.next_row().unwrap() {
            rows.push(row);
        }
        rows
    };

    let mut unprivileged = ConcreteSession::new(domain.clone());
    unprivileged.SetAuthenticatedUser("replayer_unprivileged".into(), false);
    let denied = unprivileged
        .execute("PLAN REPLAYER CAPTURE 'f0' '*'")
        .err()
        .expect("registration requires SELECT access to the task table");
    assert!(denied.to_string().contains("SELECT command denied"));
    assert!(registered().is_empty());

    session
        .execute("INSERT INTO mysql.plan_replayer_status (sql_digest, plan_digest, fail_reason, instance) VALUES ('aB09', 'cD42', NULL, 'test'), ('aB09', '*', 'retryable', 'test')")
        .unwrap();
    session
        .execute("PLAN REPLAYER CAPTURE 'aB09' 'cD42'")
        .unwrap();
    session.execute("PLAN REPLAYER CAPTURE 'aB09' '*'").unwrap();
    assert_eq!(registered(), [["aB09", "*"], ["aB09", "cD42"]]);
    let pending = domain.plan_replayer_task_collector();
    let pending_tasks = pending.tasks();
    assert_eq!(pending_tasks.len(), 1);
    assert_eq!(pending_tasks[0].sql_digest, "aB09");
    assert_eq!(pending_tasks[0].plan_digest, "*");
    let duplicate = session
        .execute("PLAN REPLAYER CAPTURE 'aB09' 'cD42'")
        .err()
        .expect("duplicate registration");
    assert_eq!(
        duplicate.to_string(),
        "plan replayer capture task already exists"
    );

    session
        .execute("PLAN REPLAYER CAPTURE REMOVE 'aB09' '*'")
        .unwrap();
    assert_eq!(registered(), [["aB09", "cD42"]]);
    assert!(pending.tasks().is_empty());
    session
        .execute("PLAN REPLAYER CAPTURE REMOVE 'aB09' 'cD42'")
        .unwrap();
    assert!(registered().is_empty());
}
