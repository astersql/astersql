// Copyright 2026 AsterSQL.

use super::CreateAnalyzeSession;

#[test]
fn insert_select_preserves_binary_bytes_across_history_copy() {
    let (domain, session) = CreateAnalyzeSession().unwrap();
    session
        .execute("create table binary_source(v blob)")
        .unwrap();
    session
        .execute("create table binary_history(v blob)")
        .unwrap();
    session
        .execute("insert into binary_source values(x'00ff7b7d')")
        .unwrap();
    session
        .execute("insert into binary_history select * from binary_source")
        .unwrap();
    let source = session.execute("select v from binary_source").unwrap();
    let history = session.execute("select v from binary_history").unwrap();
    assert_eq!(source[0].rows, history[0].rows);
    assert_eq!(
        super::row_codec::binary_runtime_bytes(&history[0].rows[0][0]),
        Some(vec![0, 255, 123, 125])
    );
    domain.close();
}

#[test]
fn test_prepare_stmt_commit_b0f09ba_metadata_reuse() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    session
        .execute("set tidb_enable_cache_prepare_stmt=on")
        .unwrap();
    session.execute("set character_set_client=gbk").unwrap();
    let prepare = || {
        session
            .prepare_protocol_statement_bytes(b"select '\xd6\xd0' as v")
            .unwrap()
    };
    let (first, _, _) = prepare();
    // A sentinel distinguishes a real hit from two identical fresh descriptions.
    session.state.borrow_mut().prepare_cache[0].fields[0]
        .column
        .SetFlen(4321);
    let (second, _, fields) = prepare();
    assert_ne!(first, second);
    assert_eq!(fields[0].column.GetFlen(), 4321);
    session.execute("set character_set_client=latin1").unwrap();
    assert_ne!(prepare().2[0].column.GetFlen(), 4321);
    assert_eq!(session.state.borrow().prepare_cache.len(), 2);
    session.execute("set character_set_client=gbk").unwrap();
    assert_eq!(prepare().2[0].column.GetFlen(), 4321);
}
