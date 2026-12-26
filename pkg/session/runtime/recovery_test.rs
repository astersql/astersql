// Copyright 2026 AsterSQL.

use super::mview_refresh_test::{fixture, query};
use super::*;

#[test]
fn flashback_rejects_shadow_before_and_after_drop() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    query(
        &session,
        "insert into mysql.tidb(variable_name,variable_value,comment) values ('tikv_gc_safe_point','20060102-15:04:05 +0000 UTC','') on duplicate key update variable_value=values(variable_value)",
    );
    let parent = f.domain.table_by_name("test", "mv_runtime").unwrap();
    let mut shadow = (*parent).clone();
    shadow.ID = 0;
    shadow.Name = ast::NewCIStr("mv_shadow");
    shadow.MaterializedView = None;
    shadow.MaterializedViewBase = None;
    shadow.MaterializedViewShadow = Some(astersql_meta_model::MaterializedViewShadowInfo {
        SourceMViewID: parent.ID,
    });
    f.domain.ddl_create_table("test", shadow, false).unwrap();
    for dropped in [false, true] {
        if dropped {
            super::mview_refresh::drop_shadow_table(&session, "test", "mv_shadow").unwrap();
        }
        for suffix in ["", " to restored"] {
            let err = session
                .execute(&format!("flashback table mv_shadow{suffix}"))
                .err()
                .expect("shadow must be rejected");
            assert!(
                err.to_string().contains(
                    "[ddl:8200]Unsupported FLASHBACK TABLE on materialized view shadow table"
                ),
                "{err}"
            );
        }
    }
    for sql in [
        "create table mv_shadow(a int)",
        "insert into mv_shadow values(20)",
        "drop table mv_shadow",
        "flashback table mv_shadow to restored",
    ] {
        query(&session, sql);
    }
    assert_eq!(query(&session, "select * from restored"), vec![vec!["20"]]);
}

#[test]
fn flashback_cluster_reads_current_and_historical_maintenance() {
    let (f, session) = fixture();
    let snapshot = || {
        f.domain
            .storage()
            .with_storage(|store| store.CurrentVersion("global"))
            .unwrap()
            .Ver
    };
    let target = snapshot();
    query(&session, "create table flashback_guard(a int)");
    query(&session, "insert into flashback_guard values (1),(2)");
    let guard = |ts| {
        session.check_runtime_flashback_cluster(&ast::FlashBackToTimestampStmt {
            FlashbackTSO: ts,
            ..Default::default()
        })
    };
    assert!(
        guard(target)
            .unwrap_err()
            .to_string()
            .contains("in current state")
    );
    query(&session, "delete from mysql.tidb_mview_refresh_info");
    assert!(
        guard(target)
            .unwrap_err()
            .to_string()
            .contains("materialized view log (ID:")
    );
    let log_only = snapshot();
    query(&session, "delete from mysql.tidb_mlog_purge_info");
    for (ts, kind) in [
        (target, "materialized view (ID:"),
        (log_only, "materialized view log (ID:"),
    ] {
        let message = guard(ts).unwrap_err().to_string();
        assert!(
            message.contains(kind) && message.contains(&format!("target snapshot at TSO {ts}")),
            "{message}"
        );
    }
    let empty = snapshot();
    query(
        &session,
        "insert into mysql.tidb_mview_refresh_info (MVIEW_ID,LAST_SUCCESS_READ_TSO) values (100,10)",
    );
    query(&session, "delete from mysql.tidb_mview_refresh_info");
    guard(empty).unwrap();
    assert_eq!(
        query(&session, "select * from flashback_guard order by a"),
        vec![vec!["1"], vec!["2"]]
    );
    query(&session, "insert into flashback_guard values (3)");
}

#[test]
fn recover_table_deletes_only_its_drop_ranges_in_metadata_transaction() {
    let (f, session) = fixture();
    EnableMockDDLForTest(&f.domain).unwrap();
    query(
        &session,
        "insert into mysql.tidb(variable_name,variable_value,comment) values ('tikv_gc_safe_point','20060102-15:04:05 +0000 UTC','') on duplicate key update variable_value=values(variable_value)",
    );
    query(&session, "create table recover_gc(a int)");
    query(&session, "drop table recover_gc");
    let id = RUNTIME_DDL_JOBS
        .lock()
        .unwrap()
        .history
        .iter()
        .rev()
        .find(|j| {
            j.domain_id == Arc::as_ptr(&f.domain) as usize
                && j.kind == "drop table"
                && j.table == "recover_gc"
        })
        .unwrap()
        .id;
    query(
        &session,
        &format!(
            "insert ignore into mysql.gc_delete_range values ({id},1,'00','01',1),({id},2,'01','02',1),(987654321,1,'02','03',1)"
        ),
    );
    let rows = || {
        query(
            &session,
            &format!("select job_id from mysql.gc_delete_range where job_id={id}"),
        )
    };
    let writer = ConcreteSession::new(f.domain.clone());
    writer.state.borrow_mut().in_restricted_sql = true;
    query(&writer, "begin optimistic");
    let mut rollback = false;
    astersql_ddl::delete_range::remove_from_gc_delete_range_with_session(
        id,
        &mut rollback,
        |sql| super::mview_refresh::sql(&writer, sql).map_err(|e| e.to_string()),
    )
    .unwrap();
    assert!(rollback);
    assert!(
        query(
            &writer,
            &format!("select job_id from mysql.gc_delete_range where job_id={id}")
        )
        .is_empty()
    );
    query(&writer, "rollback");
    assert!(rows().len() >= 2);
    query(&session, &format!("recover table by job {id}"));
    assert!(rows().is_empty());
    assert_eq!(
        query(
            &session,
            "select job_id from mysql.gc_delete_range where job_id=987654321"
        ),
        vec![vec!["987654321"]]
    );
    assert!(f.domain.table_by_name("test", "recover_gc").is_ok());
}
