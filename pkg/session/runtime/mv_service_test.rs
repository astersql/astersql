// Copyright 2026 AsterSQL.

use super::*;
use crate::runtime::{
    mview_refresh_test::{fixture_definition, query, save_meta},
    normal_ddl_fixture::Fixture,
};
use std::time::Instant;

const REFRESH_INFO: &str = "mysql.tidb_mview_refresh_info";
const PURGE_INFO: &str = "mysql.tidb_mlog_purge_info";
const NEXT: &str = "date_add(now(), interval 1 hour)";

fn create_fixture() -> (Fixture, ConcreteSession) {
    let (fixture, session) = fixture_definition(
        "CREATE TABLE src_runtime (id int primary key, g int not null, v int not null)",
        "(1,1,10)",
        "CREATE TABLE mv_runtime (g int not null, s decimal(65,0) not null, cnt bigint not null)",
        "SELECT g,sum(v),count(1) FROM test.src_runtime GROUP BY g",
    );
    let domain = &fixture.domain;
    let mut view = (*domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    view.MaterializedView.as_mut().unwrap().RefreshNext = NEXT.into();
    save_meta(&fixture, view);
    let mut log = (*domain.table_by_name("test", "$mlog$src_runtime").unwrap()).clone();
    log.MaterializedViewLog.as_mut().unwrap().PurgeNext = NEXT.into();
    save_meta(&fixture, log);
    query(
        &session,
        &format!(
            "UPDATE {PURGE_INFO} SET NEXT_PURGE_UNIX_SECONDS={}",
            chrono::Utc::now().timestamp() + 3600
        ),
    );
    query(&session, "INSERT INTO src_runtime VALUES (2,2,20)");
    register(domain).unwrap();
    (fixture, session)
}

fn eventually<T: core::fmt::Debug + PartialEq>(mut observe: impl FnMut() -> T, expected: T) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let actual = observe();
        if actual == expected {
            return;
        }
        if Instant::now() >= deadline {
            assert_eq!(actual, expected);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn test_94c5102_materialized_view_service_automatic_maintenance() {
    let (fixture, session) = create_fixture();
    let domain = &fixture.domain;
    let service = domain.get_mv_service().unwrap();
    service
        .set_task_backpressure_config(Default::default())
        .unwrap();
    for sql in [
        "SET GLOBAL tidb_mview_task_max=4",
        "SET GLOBAL tidb_mview_task_refresh_ratio=0.75",
        "SET GLOBAL tidb_mview_task_threshold_cpu=0.75",
        "SET GLOBAL tidb_mview_task_threshold_memory=0.65",
    ] {
        query(&session, sql);
    }
    assert_eq!(service.refresh_task_concurrency_ratio(), 0.75);
    assert_eq!(service.task_backpressure_config().cpu_threshold, 0.75);
    assert_eq!(service.task_backpressure_config().mem_threshold, 0.65);
    query(&session, "SET GLOBAL tidb_mview_task_threshold_cpu=0");
    query(&session, "SET GLOBAL tidb_mview_task_threshold_memory=0");
    let view = domain.table_by_name("test", "mv_runtime").unwrap();
    query(
        &session,
        &format!(
            "UPDATE {REFRESH_INFO} SET NEXT_REFRESH_UNIX_SECONDS=0 WHERE MVIEW_ID={}",
            view.ID
        ),
    );
    assert_eq!(
        query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![vec!["1", "10", "1"]]
    );
    domain.start_mv_service(None).unwrap();
    eventually(
        || query(&session, "SELECT * FROM mv_runtime ORDER BY g"),
        vec![
            vec!["1".to_owned(), "10".to_owned(), "1".to_owned()],
            vec!["2".to_owned(), "20".to_owned(), "1".to_owned()],
        ],
    );
    query(
        &session,
        &format!("UPDATE {PURGE_INFO} SET NEXT_PURGE_UNIX_SECONDS=0"),
    );
    service.notify_ddl_change();
    eventually(
        || query(&session, "SELECT count(*) FROM `$mlog$src_runtime`"),
        vec![vec!["0".to_owned()]],
    );
    domain.close();
    assert!(domain.get_mv_service().is_none());
}

#[test]
fn test_94c5102_schedule_loading_and_backoff() {
    let (fixture, session) = create_fixture();
    let domain = &fixture.domain;
    let view = domain.table_by_name("test", "mv_runtime").unwrap();
    let log = domain.table_by_name("test", "$mlog$src_runtime").unwrap();
    let helper = SqlMaintenance::new(domain);
    let cancel = Cancellation::default();
    for (task, id) in [(Task::Refresh, view.ID), (Task::Purge, log.ID)] {
        let (table, id_column, next) = task.schedule();
        let set = |value: &str| {
            query(
                &session,
                &format!("UPDATE mysql.{table} SET {next}={value} WHERE {id_column}={id}"),
            )
        };
        set("0");
        assert_eq!(
            helper.load(&cancel, task).unwrap().collect::<Vec<_>>(),
            [(id, unix(0, 0))]
        );
        let now = chrono::Utc::now().timestamp();
        let before_next = unix(now + 120, 0);
        let (applied, next_at) = helper.backoff(&cancel, task, id, before_next).unwrap();
        let next_at = next_at.expect("the NEXT expression schedules another run");
        assert!(applied);
        assert!((unix(now + 3600, 0)..=unix(now + 3610, 0)).contains(&next_at));
        let cooldown = unix(now + 7200, 0);
        assert_eq!(
            helper.backoff(&cancel, task, id, cooldown).unwrap(),
            (true, Some(cooldown))
        );
        query(&session, "BEGIN PESSIMISTIC");
        query(
            &session,
            &format!("SELECT {next} FROM mysql.{table} WHERE {id_column}={id} FOR UPDATE NOWAIT"),
        );
        assert_eq!(
            helper.backoff(&cancel, task, id, cooldown).unwrap(),
            (false, None)
        );
        query(&session, "ROLLBACK");
        set("NULL");
        assert_eq!(helper.load(&cancel, task).unwrap().count(), 0);
        assert_eq!(
            helper.backoff(&cancel, task, id, cooldown).unwrap(),
            (true, None)
        );
        assert_eq!(
            helper.backoff(&cancel, task, i64::MAX, cooldown).unwrap(),
            (false, None)
        );
        assert_eq!(helper.execute(&cancel, task, i64::MAX).unwrap(), None);

        let name = match task {
            Task::Refresh => "mv_runtime",
            Task::Purge => "$mlog$src_runtime",
        };
        let set_next_expression = |expression: &str| {
            let mut table = (*domain.table_by_name("test", name).unwrap()).clone();
            match task {
                Task::Refresh => {
                    table.MaterializedView.as_mut().unwrap().RefreshNext = expression.into()
                }
                Task::Purge => {
                    table.MaterializedViewLog.as_mut().unwrap().PurgeNext = expression.into()
                }
            }
            save_meta(&fixture, table);
        };
        set_next_expression(")");
        set("0");
        assert_eq!(
            helper.backoff(&cancel, task, id, cooldown).unwrap(),
            (true, Some(cooldown))
        );
        set_next_expression("");
        assert_eq!(
            helper.backoff(&cancel, task, id, cooldown).unwrap(),
            (true, None)
        );
        assert_eq!(helper.load(&cancel, task).unwrap().count(), 0);
    }
    domain.close();
}

#[test]
fn test_bootstrap_session_impl_commit_94c5102() {
    use crate::runtime::CanonicalSessionFactory;
    use std::path::PathBuf;
    struct StoreDir(PathBuf);
    impl Drop for StoreDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let dir = StoreDir(
        std::env::temp_dir().join(format!("astersql-mv-service-{}", uuid::Uuid::new_v4())),
    );
    let factory = CanonicalSessionFactory::from_local_store(&dir.0).unwrap();
    let domain = factory.domain();
    let service = domain
        .get_mv_service()
        .expect("serving bootstrap registers maintenance");
    let session = factory.create_session();
    query(
        &session,
        &format!(
            "INSERT INTO {REFRESH_INFO} (MVIEW_ID,NEXT_REFRESH_UNIX_SECONDS) VALUES (424242,{})",
            chrono::Utc::now().timestamp() + 3600
        ),
    );
    domain.notify_mv_service_ddl();
    eventually(|| service.pending_task_counts(), (0, 1));
    query(&session, "SET GLOBAL tidb_mview_task_refresh_ratio=0.75");
    domain.close();
    assert!(domain.get_mv_service().is_none());
    drop(session);
    drop(factory);

    let restarted = CanonicalSessionFactory::from_local_store(&dir.0).unwrap();
    assert_eq!(
        restarted
            .domain()
            .get_mv_service()
            .unwrap()
            .refresh_task_concurrency_ratio(),
        0.75
    );
    restarted.domain().close();
}

#[test]
fn test_94c5102_durable_owner_notifier_uses_pooled_sql_sessions() {
    use astersql_ddl_notifier::{
        Error, NewCreateTableEvent, NewDDLNotifier, OpenTableStore, PubSchemeChangeToStore,
        SessionPool,
    };

    let (fixture, session) = create_fixture();
    let store = OpenTableStore("mysql", "tidb_ddl_notifier");
    let pooled = Arc::clone(&fixture.pool);
    let notifier = NewDDLNotifier(
        SessionPool::TryNew(move || pooled.acquire_notifier_session().map_err(Error::Message)),
        store.clone(),
        Duration::from_secs(60),
    );
    fixture.domain.register_mv_service_ddl_handler(&notifier);
    notifier.OnBecomeOwner();
    let view = fixture.domain.table_by_name("test", "mv_runtime").unwrap();
    let job_id = 424242;
    {
        let publisher = fixture.pool.acquire_notifier_session().unwrap();
        PubSchemeChangeToStore(
            &publisher,
            job_id,
            -1,
            NewCreateTableEvent(Some(Box::new((*view).clone()))),
            store.as_ref(),
        )
        .unwrap();
    }
    let sql =
        format!("SELECT processed_by_flag FROM mysql.tidb_ddl_notifier WHERE ddl_job_id={job_id}");
    assert_eq!(query(&session, &sql), vec![vec!["0"]]);
    notifier.ProcessEvents().unwrap();
    assert!(notifier.Errors().is_empty(), "{:?}", notifier.Errors());
    assert!(query(&session, &sql).is_empty());
    notifier.OnRetireOwner();
}
