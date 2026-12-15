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
fn TestNeedAnalyzeMLog() {
    let base = astersql_statistics_handle::TableStats {
        realtime_count: astersql_statistics::EffectiveAutoAnalyzeMinCnt(),
        initialized: true,
        ..Default::default()
    };
    assert_eq!(need_analyze_mlog(None, 0.5), (false, String::new()));
    assert_eq!(
        need_analyze_mlog(
            Some(&astersql_statistics_handle::TableStats {
                pseudo: true,
                ..base.clone()
            }),
            0.5,
        ),
        (false, String::new())
    );
    assert_eq!(
        need_analyze_mlog(
            Some(&astersql_statistics_handle::TableStats {
                realtime_count: base.realtime_count - 1,
                ..base.clone()
            }),
            0.5,
        ),
        (false, String::new())
    );
    assert_eq!(
        need_analyze_mlog(Some(&base), 0.5),
        (true, "mlog unanalyzed".to_owned())
    );
    let analyzed = astersql_statistics_handle::TableStats {
        last_analyze_version: 1,
        analyze_count: 1_000,
        modify_count: 500,
        realtime_count: 1_500,
        initialized: true,
        ..Default::default()
    };
    assert_eq!(
        need_analyze_mlog(Some(&analyzed), 0.5),
        (false, String::new())
    );
    assert_eq!(
        need_analyze_mlog(
            Some(&astersql_statistics_handle::TableStats {
                modify_count: 501,
                ..analyzed.clone()
            }),
            0.5,
        ),
        (true, "too many mlog modifications(501/1000>0.5)".to_owned())
    );
    assert_eq!(
        need_analyze_mlog(
            Some(&astersql_statistics_handle::TableStats {
                modify_count: 1_000,
                ..analyzed
            }),
            0.0,
        ),
        (false, String::new())
    );
}

#[test]
fn TestServerHelperMLogAnalyzeControls() {
    let (fixture, _) = create_fixture();
    let helper = SqlMaintenance::new(&fixture.domain);
    let canceled = Cancellation::default();
    canceled.cancel();
    assert!(
        helper
            .load_all_tidb_mv_log_analyze_tasks(&canceled, helper.as_ref())
            .unwrap()
            .is_empty()
    );

    fixture.domain.close();
    assert!(
        helper
            .load_all_tidb_mv_log_analyze_tasks(&Cancellation::default(), helper.as_ref(),)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn TestServerHelperAnalyzeMVLogExecutesEligibleLog() {
    let (fixture, session) = create_fixture();
    let values = (3..=1_003)
        .map(|id| format!("({id},{id},{id})"))
        .collect::<Vec<_>>()
        .join(",");
    query(
        &session,
        &format!("INSERT INTO src_runtime VALUES {values}"),
    );
    fixture.domain.flush_stats().unwrap();
    fixture.domain.update_stats().unwrap();

    let log = fixture
        .domain
        .table_by_name("test", "$mlog$src_runtime")
        .unwrap();
    let helper = SqlMaintenance::new(&fixture.domain);
    let cancel = Cancellation::default();
    let tasks = helper
        .load_all_tidb_mv_log_analyze_tasks(&cancel, helper.as_ref())
        .unwrap();
    assert_eq!(tasks.keys().copied().collect::<Vec<_>>(), [log.ID]);

    helper
        .analyze_mv_log(&cancel, helper.as_ref(), log.ID)
        .unwrap();
    fixture.domain.update_stats().unwrap();
    let stats = fixture
        .domain
        .stats_handle()
        .lock()
        .unwrap()
        .non_pseudo_physical_table_stats(log.ID)
        .cloned()
        .expect("analyzed MV log statistics");
    assert!(stats.last_analyze_version > 0);
    assert_eq!(stats.modify_count, 0);
    assert!(
        helper
            .load_all_tidb_mv_log_analyze_tasks(&cancel, helper.as_ref())
            .unwrap()
            .is_empty()
    );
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

const FRESHNESS_ALERTS: &str = "mysql.tidb_mview_refresh_alert";

fn tso_at(millis: i64) -> u64 {
    (millis as u64) << TSO_LOGICAL_BITS
}

#[test]
#[allow(non_snake_case)]
fn TestServerHelperLoadAllTiDBMVRefresh() {
    let (fixture, session) = create_fixture();
    let helper = SqlMaintenance::new(&fixture.domain);
    let cancel = Cancellation::default();
    let view_id = fixture
        .domain
        .table_by_name("test", "mv_runtime")
        .unwrap()
        .ID;
    let snapshot_millis = extract_physical(
        helper
            .current_tso(&cancel, helper.as_ref())
            .expect("current TSO"),
    );
    let snapshot = timestamp_literal(unix_milli(snapshot_millis)).unwrap();
    query(
        &session,
        &format!(
            "UPDATE {REFRESH_INFO}
             SET NEXT_REFRESH_UNIX_SECONDS={},LAST_SUCCESS_READ_TSO={}
             WHERE MVIEW_ID={view_id}",
            snapshot_millis.div_euclid(1000) + 3_600,
            tso_at(snapshot_millis)
        ),
    );
    query(
        &session,
        &format!(
            "INSERT INTO {FRESHNESS_ALERTS}
             (MVIEW_ID,MVIEW_SCHEMA,MVIEW_NAME,ALERT_LEVEL,LAST_SUCCESS_SNAPSHOT_TIME)
             VALUES ({view_id},'test','mv_runtime','warning',{snapshot})"
        ),
    );

    let tasks = helper
        .load_all_tidb_mv_refresh(&cancel, helper.as_ref())
        .unwrap();
    assert_eq!(
        tasks[&view_id].persisted_refresh_alert_state(),
        (Some("warning".to_owned()), true)
    );

    query(
        &session,
        &format!(
            "UPDATE {FRESHNESS_ALERTS}
             SET LAST_SUCCESS_SNAPSHOT_TIME=DATE_SUB({snapshot},INTERVAL 1 SECOND)
             WHERE MVIEW_ID={view_id}"
        ),
    );
    let tasks = helper
        .load_all_tidb_mv_refresh(&cancel, helper.as_ref())
        .unwrap();
    assert_eq!(
        tasks[&view_id].persisted_refresh_alert_state(),
        (Some("warning".to_owned()), false)
    );

    query(
        &session,
        &format!("DELETE FROM {FRESHNESS_ALERTS} WHERE MVIEW_ID={view_id}"),
    );
    let tasks = helper
        .load_all_tidb_mv_refresh(&cancel, helper.as_ref())
        .unwrap();
    assert_eq!(
        tasks[&view_id].persisted_refresh_alert_state(),
        (None, false)
    );
    fixture.domain.close();
}

fn insert_history(
    session: &ConcreteSession,
    history: &HistoryTable,
    object_column: &str,
    tso: u64,
    object_id: u64,
    status: &str,
    start: i64,
    heartbeat: Option<i64>,
) {
    let HistoryTable { table, prefix, .. } = history;
    let start = timestamp_literal(unix_milli(start)).unwrap();
    let heartbeat = heartbeat
        .map(|millis| timestamp_literal(unix_milli(millis)).unwrap())
        .unwrap_or_else(|| "NULL".into());
    query(
        session,
        &format!(
            "INSERT INTO {table} ({prefix}_JOB_ID,{object_column},{prefix}_METHOD,{prefix}_STATUS,
        {prefix}_START_TIME,LAST_HEARTBEAT_TIME,{prefix}_ROWS)
        VALUES ({tso},{object_id},'manual',{status},{start},{heartbeat},0)"
        ),
    );
}

#[test]
fn test_commit_cf72743_materialized_view_service_history_maintenance() {
    let (fixture, session) = create_fixture();
    let domain = &fixture.domain;
    let service = domain.get_mv_service().unwrap();
    service
        .set_mview_refresh_hist_retention(Duration::from_millis(1))
        .unwrap();
    service
        .set_mlog_purge_hist_retention(Duration::from_millis(1))
        .unwrap();
    query(&session, "SET GLOBAL tidb_mview_refresh_hist_time=48");
    query(&session, "SET GLOBAL tidb_mlog_purge_hist_time=48");
    assert_eq!(
        service.history_gc_retentions(),
        (
            Duration::from_secs(48 * 3600),
            Duration::from_secs(48 * 3600)
        )
    );
    let helper = SqlMaintenance::new(domain);
    let now = extract_physical(
        helper
            .current_tso(&Cancellation::default(), helper.as_ref())
            .unwrap(),
    );
    let (old, stale, recent) = (
        now - 49 * 3_600_000,
        now - 36 * 3_600_000,
        now - 2 * 3_600_000,
    );
    for (history, object) in [(&REFRESH_HISTORY, "MVIEW_ID"), (&PURGE_HISTORY, "MLOG_ID")] {
        for (id, tso, status, start, heartbeat) in [
            (101, tso_at(old), "'success'", old, None),
            (102, tso_at(old) + 1, "NULL", old, None),
            (103, tso_at(recent), "'success'", recent, None),
            (104, tso_at(old) + 2, "'running'", old, Some(now)),
            (105, tso_at(stale), "'running'", stale, None),
        ] {
            insert_history(&session, history, object, tso, id, status, start, heartbeat);
        }
    }
    domain.start_mv_service(None).unwrap();
    for (history, object) in [(&REFRESH_HISTORY, "MVIEW_ID"), (&PURGE_HISTORY, "MLOG_ID")] {
        let HistoryTable { table, prefix, .. } = history;
        eventually(
            || {
                query(
                    &session,
                    &format!(
                        "SELECT {object},{prefix}_STATUS FROM {table} WHERE {object} BETWEEN 101 AND 105 ORDER BY {object}"
                    ),
                )
            },
            vec![
                vec!["103".to_owned(), "success".to_owned()],
                vec!["104".to_owned(), "running".to_owned()],
                vec!["105".to_owned(), "orphaned".to_owned()],
            ],
        );
        assert_eq!(query(&session, &format!(
            "SELECT {prefix}_END_TIME IS NOT NULL,{prefix}_DURATION_SEC IS NOT NULL,{prefix}_FAILED_REASON IS NOT NULL
             FROM {table} WHERE {object}=105"
        )), vec![vec!["1", "1", "1"]]);
    }
    domain.close();
}

#[test]
fn test_commit_cf72743_materialized_view_service_freshness_and_accumulation() {
    let (fixture, session) = create_fixture();
    let domain = &fixture.domain;
    let helper = SqlMaintenance::new(domain);
    let cancel = Cancellation::default();
    assert!(
        helper
            .load_all_tidb_mv_log_accumulation_tasks(&cancel, helper.as_ref())
            .unwrap()
            .is_empty()
    );
    let mut log = (*domain.table_by_name("test", "$mlog$src_runtime").unwrap()).clone();
    let log_id = log.ID;
    log.MaterializedViewLog
        .as_mut()
        .unwrap()
        .LogAccumulationAlertRows = Some(1);
    save_meta(&fixture, log);
    query(
        &session,
        "INSERT INTO src_runtime VALUES (3,3,30), (4,4,40)",
    );
    let tasks = helper
        .load_all_tidb_mv_log_accumulation_tasks(&cancel, helper.as_ref())
        .unwrap();
    assert_eq!(tasks[&log_id].alert_rows, 1);
    assert!(
        helper
            .load_tidb_mv_log_accumulation_row_counts(&cancel, helper.as_ref(), &tasks)
            .unwrap()[&log_id]
            > 1
    );

    let now = extract_physical(helper.current_tso(&cancel, helper.as_ref()).unwrap());
    let mut view = (*domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    let metadata = view.MaterializedView.as_mut().unwrap();
    metadata.AlertWarningSec = 3600;
    metadata.AlertOverdueSec = 7200;
    let view_id = view.ID;
    let metadata = metadata.clone();
    save_meta(&fixture, view);
    let next = now.div_euclid(1000) + 3600;
    query(
        &session,
        &format!(
            "UPDATE {REFRESH_INFO} SET NEXT_REFRESH_UNIX_SECONDS={next},LAST_SUCCESS_READ_TSO={} WHERE MVIEW_ID={view_id}",
            tso_at(now - 5_400_000)
        ),
    );
    for (name, age, enabled) in [
        ("mv_overdue", 10_800_000, true),
        ("mv_recovered", 0, true),
        ("mv_disabled", 0, false),
    ] {
        query(
            &session,
            &format!("CREATE TABLE {name} (g int,s decimal(65,0),cnt bigint)"),
        );
        let mut view = (*domain.table_by_name("test", name).unwrap()).clone();
        let id = view.ID;
        view.MaterializedView = Some(metadata.clone());
        save_meta(&fixture, view);
        let due = if enabled {
            next.to_string()
        } else {
            "NULL".to_owned()
        };
        query(
            &session,
            &format!(
            "INSERT INTO {REFRESH_INFO} (MVIEW_ID,NEXT_REFRESH_UNIX_SECONDS,LAST_SUCCESS_READ_TSO)
             VALUES ({id},{due},{})", tso_at(now - age)
        ),
        );
        if age == 0 {
            query(
                &session,
                &format!(
                "INSERT INTO {FRESHNESS_ALERTS} (MVIEW_ID,MVIEW_NAME,ALERT_LEVEL,REFRESH_FAILED)
                 VALUES ({id},'{name}','overdue','YES')"
            ),
            );
        }
    }
    query(
        &session,
        &format!(
            "INSERT INTO {FRESHNESS_ALERTS} (MVIEW_ID,MVIEW_NAME,ALERT_LEVEL)
         VALUES (-1,'deleted','warning')"
        ),
    );
    let expected = [
        ["mv_disabled", "", "YES"],
        ["mv_overdue", "overdue", ""],
        ["mv_recovered", "", "YES"],
        ["mv_runtime", "warning", ""],
    ]
    .map(|row| row.map(str::to_owned).to_vec())
    .to_vec();
    let service = domain.get_mv_service().unwrap();
    domain.start_mv_service(None).unwrap();
    eventually(
        || {
            query(
                &session,
                &format!(
                    "SELECT MVIEW_NAME,IFNULL(ALERT_LEVEL,''),IFNULL(REFRESH_FAILED,'')
         FROM {FRESHNESS_ALERTS} ORDER BY 1"
                ),
            )
        },
        expected,
    );
    eventually(
        || {
            let snapshot = service.metrics_snapshot();
            (
                snapshot.refresh_warning_count,
                snapshot.refresh_overdue_count,
                snapshot.log_accumulation_count,
            )
        },
        (1, 1, 1),
    );
    for kind in [
        "mv_refresh_warning",
        "mv_refresh_overdue",
        "mvlog_accumulation",
    ] {
        eventually(
            || {
                astersql_metrics::MVServiceTaskStatusGaugeVec
                    .with_label_values(&["service", kind])
                    .get()
            },
            1.0,
        );
    }
    domain.close();
}

#[test]
fn test_commit_cf72743_history_helper_count_budget_and_separate_retentions() {
    let (fixture, session) = create_fixture();
    let helper = SqlMaintenance::new(&fixture.domain);
    let cancel = Cancellation::default();
    let current = helper.current_tso(&cancel, helper.as_ref()).unwrap();
    let now = extract_physical(current);
    let day = Duration::from_secs(24 * 3600);
    for (history, object) in [(&REFRESH_HISTORY, "MVIEW_ID"), (&PURGE_HISTORY, "MLOG_ID")] {
        for (id, hours, status) in [
            (101, 36, "NULL"),
            (102, 12, "'success'"),
            (103, 6, "'success'"),
            (104, 4, "'running'"),
        ] {
            let start = now - hours * 3_600_000;
            insert_history(
                &session,
                history,
                object,
                tso_at(start),
                id,
                status,
                start,
                None,
            );
        }
        assert!(
            history
                .reconcile_statement("'2026-01-01'")
                .contains(&format!("FORCE INDEX ({})", history.status_index))
        );
    }
    helper
        .purge_mv_history_before_tso(&cancel, helper.as_ref(), current, day, day * 2)
        .unwrap();
    assert_eq!(
        query(
            &session,
            "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_hist WHERE MVIEW_ID >= 101 ORDER BY MVIEW_ID"
        ),
        vec![vec!["102"], vec!["103"], vec!["104"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT MLOG_ID FROM mysql.tidb_mlog_purge_hist WHERE MLOG_ID >= 101 ORDER BY MLOG_ID"
        ),
        vec![vec!["101"], vec!["102"], vec!["103"], vec!["104"]]
    );
    helper
        .with_session(&cancel, |session| {
            PURGE_HISTORY.purge_by_count(&cancel, session, 2)
        })
        .unwrap();
    assert_eq!(
        query(
            &session,
            "SELECT MLOG_ID FROM mysql.tidb_mlog_purge_hist WHERE MLOG_ID >= 101 ORDER BY MLOG_ID"
        ),
        vec![vec!["103"], vec!["104"]]
    );
    helper
        .purge_mv_history_before_tso(
            &cancel,
            helper.as_ref(),
            current,
            Duration::ZERO,
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(
        query(
            &session,
            "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_hist WHERE MVIEW_ID >= 101"
        ),
        vec![vec!["104"]]
    );
    assert_eq!(
        query(
            &session,
            "SELECT MLOG_ID FROM mysql.tidb_mlog_purge_hist WHERE MLOG_ID >= 101"
        ),
        vec![vec!["104"]]
    );
    fixture.domain.close();
}

#[test]
fn test_commit_cf72743_refresh_alert_sql_preserves_failure_during_upsert_and_recovery() {
    use astersql_mvservice::service::RefreshAlertLevel;

    let (fixture, session) = create_fixture();
    let helper = SqlMaintenance::new(&fixture.domain);
    let cancel = Cancellation::default();
    let now = unix_milli(extract_physical(
        helper.current_tso(&cancel, helper.as_ref()).unwrap(),
    ));
    let view_id = fixture
        .domain
        .table_by_name("test", "mv_runtime")
        .unwrap()
        .ID;
    query(
        &session,
        &format!(
            "INSERT INTO {FRESHNESS_ALERTS} (MVIEW_ID,REFRESH_FAILED) VALUES ({view_id},'YES')"
        ),
    );
    let mut state = RefreshAlertState {
        view_id,
        identity: RefreshAlertIdentity {
            schema_name: "test".into(),
            view_name: "a view's name".into(),
            warning_seconds: 1,
            overdue_seconds: 2,
        },
        last_success_time: Some(now - 1_000_000_000),
        level: Some(RefreshAlertLevel::Warning),
    };
    helper
        .sync_mv_refresh_alert_states(&cancel, helper.as_ref(), now, std::slice::from_ref(&state))
        .unwrap();
    let snapshot = timestamp_literal(state.last_success_time.unwrap()).unwrap();
    assert_eq!(
        query(
            &session,
            &format!(
                "SELECT MVIEW_NAME,ALERT_LEVEL,REFRESH_FAILED,LAST_SUCCESS_SNAPSHOT_TIME={snapshot}
         FROM {FRESHNESS_ALERTS} WHERE MVIEW_ID={view_id}"
            )
        ),
        vec![vec!["a view's name", "warning", "YES", "1"]]
    );
    state.level = None;
    helper
        .sync_mv_refresh_alert_states(&cancel, helper.as_ref(), now, &[state])
        .unwrap();
    assert_eq!(
        query(
            &session,
            &format!(
                "SELECT ALERT_LEVEL IS NULL,REFRESH_FAILED FROM {FRESHNESS_ALERTS} WHERE MVIEW_ID={view_id}"
            )
        ),
        vec![vec!["1", "YES"]]
    );
    fixture.domain.close();
}

#[test]
fn test_commit_cf72743_reconcile_stale_history_rows() {
    let (fixture, session) = create_fixture();
    let helper = SqlMaintenance::new(&fixture.domain);
    let cancel = Cancellation::default();
    let current = helper.current_tso(&cancel, helper.as_ref()).unwrap();
    let now = extract_physical(current);
    let stale = now - 36 * 3_600_000;
    for (history, object) in [(&REFRESH_HISTORY, "MVIEW_ID"), (&PURGE_HISTORY, "MLOG_ID")] {
        for (id, started) in [(105, stale), (106, now - 24 * 3_600_000)] {
            insert_history(
                &session,
                history,
                object,
                tso_at(started),
                id,
                "'running'",
                started,
                None,
            );
        }
    }
    helper
        .purge_mv_history_before_tso(
            &cancel,
            helper.as_ref(),
            current,
            Duration::from_secs(48 * 3600),
            Duration::from_secs(48 * 3600),
        )
        .unwrap();
    for (history, object) in [(&REFRESH_HISTORY, "MVIEW_ID"), (&PURGE_HISTORY, "MLOG_ID")] {
        let HistoryTable { table, prefix, .. } = history;
        assert_eq!(
            query(
                &session,
                &format!(
            "SELECT {prefix}_STATUS,{prefix}_END_TIME IS NOT NULL,{prefix}_DURATION_SEC IS NOT NULL,
             {prefix}_FAILED_REASON IS NOT NULL FROM {table} WHERE {object} IN (105,106) ORDER BY {object}"
        )
            ),
            vec![vec!["orphaned", "1", "1", "1"], vec!["running", "0", "0", "0"]]
        );
    }
    fixture.domain.close();
}

#[test]
fn materialized_refresh_and_purge_schedule_use_utc_and_pipes_as_concat() {
    let (fixture, session) = create_fixture();
    query(&session, "set time_zone='+08:00'");
    let sql = "cast(date_add('2030-01-01', interval (1 || 2) day) as datetime)";
    let mode = astersql_parser_mysql::r#const::GetSQLMode("PIPES_AS_CONCAT").unwrap();
    let expected = "2030-01-13T00:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap()
        .timestamp();
    let mut view = (*fixture.domain.table_by_name("test", "mv_runtime").unwrap()).clone();
    let info = view.MaterializedView.as_mut().unwrap();
    info.RefreshScheduleSQLMode = mode;
    info.RefreshNext = sql.into();
    assert_eq!(Task::Refresh.resolve_next(&view).unwrap(), Some(expected));
    let mut log = (*fixture
        .domain
        .table_by_name("test", "$mlog$src_runtime")
        .unwrap())
    .clone();
    let info = log.MaterializedViewLog.as_mut().unwrap();
    info.PurgeScheduleSQLMode = mode;
    info.PurgeNext = sql.into();
    assert_eq!(Task::Purge.resolve_next(&log).unwrap(), Some(expected));
}

#[test]
fn mview_ddl_persisted_schedule_resolves_with_saved_mode() {
    use astersql_meta_model::group_3::{
        ACTION_ALTER_MATERIALIZED_VIEW_LOG_PURGE, ACTION_ALTER_MATERIALIZED_VIEW_REFRESH,
    };
    let (fixture, session) = create_fixture();
    crate::runtime::EnableMockDDLForTest(&fixture.domain).unwrap();
    query(&session, "set time_zone='+08:00'");
    query(&session, "set sql_mode='PIPES_AS_CONCAT'");
    let mode =
        astersql_parser_mysql::r#const::GetSQLMode(&session.state.borrow().sql_mode).unwrap();
    let sql = "cast(date_add('2030-01-01', interval (1 || 2) day) as datetime)";
    session
        .submit_normal_action(
            "test",
            "mv_runtime",
            ACTION_ALTER_MATERIALIZED_VIEW_REFRESH,
            serde_json::json!({
                "refresh_method":"FAST","refresh_start_with":"CURRENT_DATE()","refresh_next":sql,
                "refresh_schedule_sql_mode":mode.0,"update_refresh_schedule":true
            }),
        )
        .unwrap();
    session
        .submit_normal_action(
            "test",
            "$mlog$src_runtime",
            ACTION_ALTER_MATERIALIZED_VIEW_LOG_PURGE,
            serde_json::json!({
                "purge_method":"SCHEDULE","purge_start_with":"CURRENT_DATE()","purge_next":sql,
                "purge_schedule_sql_mode":mode.0,"update_purge_schedule":true
            }),
        )
        .unwrap();
    query(&session, "set sql_mode=''");
    let expected = "2030-01-13T00:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap()
        .timestamp();
    for (name, task) in [
        ("mv_runtime", Task::Refresh),
        ("$mlog$src_runtime", Task::Purge),
    ] {
        let id = fixture.domain.table_by_name("test", name).unwrap().ID;
        let table = fixture.reader().get_table(fixture.db, id).unwrap().unwrap();
        let (start, next, saved) = match task {
            Task::Refresh => {
                let v = table.MaterializedView.as_ref().unwrap();
                (
                    &v.RefreshStartWith,
                    &v.RefreshNext,
                    v.RefreshScheduleSQLMode,
                )
            }
            Task::Purge => {
                let l = table.MaterializedViewLog.as_ref().unwrap();
                (&l.PurgeStartWith, &l.PurgeNext, l.PurgeScheduleSQLMode)
            }
        };
        assert_eq!(start, "CURRENT_DATE()");
        assert_eq!(next, sql);
        assert_eq!(saved, mode);
        assert_eq!(task.resolve_next(&table).unwrap(), Some(expected));
    }
}
