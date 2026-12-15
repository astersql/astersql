// Copyright 2026 AsterSQL.

use super::normal_ddl_create_materialized_view_test::{run, seed, setup};
use super::normal_ddl_fixture::hex;
use astersql_meta_model::{
    SchemaState,
    group_2::{
        DropTableArgs, JobArgs,
        ast::{Ident, NewCIStr},
    },
    group_3::{
        ACTION_DROP_MATERIALIZED_VIEW, ACTION_DROP_MATERIALIZED_VIEW_LOG, Job, JobState, JobVersion,
    },
};

fn drop_job(version: JobVersion, action: u8, schema: i64, table: i64, name: &str) -> Job {
    let mut job = Job {
        id: 99817 + i64::from(action),
        tp: action,
        schema_id: schema,
        table_id: table,
        schema_name: "test".into(),
        table_name: name.into(),
        state: JobState::Queueing,
        version,
        ..Default::default()
    };
    let args = DropTableArgs {
        Identifiers: vec![Ident {
            Schema: NewCIStr("test"),
            Name: NewCIStr(name),
        }],
        ..Default::default()
    };
    job.raw_args = serde_json::to_vec(&if version == JobVersion::V1 {
        serde_json::Value::Array(args.getArgsV1(&job))
    } else {
        serde_json::to_value(args).unwrap()
    })
    .unwrap();
    job
}

fn install_job(fixture: &super::normal_ddl_fixture::Fixture, job: &mut Job) {
    let wire = astersql_meta::encode_go_ddl_job(job, false).unwrap();
    fixture.pool.acquire().unwrap().query(format!(
        "INSERT INTO mysql.tidb_ddl_job (job_id,reorg,schema_ids,table_ids,job_meta,type,processing) VALUES ({},0,'{}','{}',X'{}',{},0)",
        job.id,
        job.schema_id,
        job.table_id,
        hex(&wire),
        job.tp
    )).unwrap();
}

fn drop_view(version: JobVersion) {
    let (fixture, mut view, create) = setup(version);
    view.State = SchemaState::Public;
    seed(&fixture, &view);
    fixture.pool.acquire().unwrap().query(format!("INSERT INTO mysql.tidb_mview_fast_refresh_source_info (MVIEW_ID,MLOG_ID) VALUES ({},10)",view.ID)).unwrap();
    fixture
        .pool
        .acquire()
        .unwrap()
        .query(format!(
            "INSERT INTO mysql.tidb_mview_refresh_info (MVIEW_ID) VALUES ({})",
            view.ID
        ))
        .unwrap();
    fixture
        .pool
        .acquire()
        .unwrap()
        .query(format!(
            "INSERT INTO mysql.tidb_mview_refresh_alert (MVIEW_ID) VALUES ({})",
            view.ID
        ))
        .unwrap();

    let mut job = drop_job(
        version,
        ACTION_DROP_MATERIALIZED_VIEW,
        create.schema_id,
        view.ID,
        &view.Name.L,
    );
    install_job(&fixture, &mut job);
    for expected in [
        SchemaState::WriteOnly,
        SchemaState::DeleteOnly,
        SchemaState::None,
    ] {
        run(&fixture, &mut job).unwrap();
        assert_eq!(job.schema_state, expected, "{:?}", job.error);
    }
    assert_eq!(job.state, JobState::Done);
    assert!(astersql_ddl::persistent_actions::handler_available(
        ACTION_DROP_MATERIALIZED_VIEW
    ));
    assert!(
        fixture
            .reader()
            .get_table(create.schema_id, view.ID)
            .unwrap()
            .is_none()
    );

    let base = fixture
        .reader()
        .get_table(create.schema_id, fixture.table)
        .unwrap()
        .unwrap();
    let base_info = base.MaterializedViewBase.unwrap();
    assert_eq!(base_info.MViewIDs, vec![7001]);
    let log = fixture
        .reader()
        .get_table(create.schema_id, base_info.MLogID)
        .unwrap()
        .unwrap();
    assert_eq!(
        log.MaterializedViewLog.unwrap().DependentMViewIDs,
        vec![7001]
    );
    assert!(
        fixture
            .pool
            .acquire()
            .unwrap()
            .query(format!(
                "SELECT MLOG_ID FROM mysql.tidb_mview_fast_refresh_source_info WHERE MVIEW_ID={}",
                view.ID
            ))
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .pool
            .acquire()
            .unwrap()
            .query(format!(
                "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_info WHERE MVIEW_ID={}",
                view.ID
            ))
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .pool
            .acquire()
            .unwrap()
            .query(format!(
                "SELECT MVIEW_ID FROM mysql.tidb_mview_refresh_alert WHERE MVIEW_ID={}",
                view.ID
            ))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn drop_materialized_view_v1_cleans_dependencies_and_maintenance_state() {
    drop_view(JobVersion::V1);
}

#[test]
fn drop_materialized_view_v2_cleans_dependencies_and_maintenance_state() {
    drop_view(JobVersion::V2);
}

#[test]
fn drop_materialized_view_log_rechecks_dependents_in_worker() {
    let (fixture, _view, create) = setup(JobVersion::V2);
    let base = fixture
        .reader()
        .get_table(create.schema_id, fixture.table)
        .unwrap()
        .unwrap();
    let log_id = base.MaterializedViewBase.unwrap().MLogID;
    let log = fixture
        .reader()
        .get_table(create.schema_id, log_id)
        .unwrap()
        .unwrap();
    let mut job = drop_job(
        JobVersion::V2,
        ACTION_DROP_MATERIALIZED_VIEW_LOG,
        create.schema_id,
        log_id,
        &log.Name.L,
    );
    install_job(&fixture, &mut job);
    run(&fixture, &mut job).unwrap();
    let error = job.error.as_deref().unwrap_or_default();
    assert!(
        error.contains("dependent materialized views exist"),
        "{error}"
    );
    assert_eq!(job.state, JobState::Cancelled);
    assert_eq!(
        fixture
            .reader()
            .get_table(create.schema_id, log_id)
            .unwrap()
            .unwrap()
            .State,
        SchemaState::Public
    );
}

#[test]
fn drop_materialized_view_log_cleans_base_and_purge_state() {
    let (fixture, _view, create) = setup(JobVersion::V2);
    let mut base = fixture
        .reader()
        .get_table(create.schema_id, fixture.table)
        .unwrap()
        .unwrap();
    let log_id = base.MaterializedViewBase.as_ref().unwrap().MLogID;
    base.MaterializedViewBase.as_mut().unwrap().MViewIDs.clear();
    seed(&fixture, &base);
    let mut log = fixture
        .reader()
        .get_table(create.schema_id, log_id)
        .unwrap()
        .unwrap();
    log.MaterializedViewLog
        .as_mut()
        .unwrap()
        .DependentMViewIDs
        .clear();
    seed(&fixture, &log);
    fixture
        .pool
        .acquire()
        .unwrap()
        .query(format!(
            "INSERT INTO mysql.tidb_mlog_purge_info (MLOG_ID) VALUES ({log_id})"
        ))
        .unwrap();
    let mut job = drop_job(
        JobVersion::V2,
        ACTION_DROP_MATERIALIZED_VIEW_LOG,
        create.schema_id,
        log_id,
        &log.Name.L,
    );
    install_job(&fixture, &mut job);
    for expected in [
        SchemaState::WriteOnly,
        SchemaState::DeleteOnly,
        SchemaState::None,
    ] {
        run(&fixture, &mut job).unwrap();
        assert_eq!(job.schema_state, expected, "{:?}", job.error);
    }
    assert_eq!(job.state, JobState::Done);
    assert!(
        fixture
            .reader()
            .get_table(create.schema_id, log_id)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .reader()
            .get_table(create.schema_id, fixture.table)
            .unwrap()
            .unwrap()
            .MaterializedViewBase
            .is_none()
    );
    assert!(
        fixture
            .pool
            .acquire()
            .unwrap()
            .query(format!(
                "SELECT MLOG_ID FROM mysql.tidb_mlog_purge_info WHERE MLOG_ID={log_id}"
            ))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn mlog_name_length_by_rune_and_reuse_after_drop() {
    use super::mview_refresh_test::query;
    use astersql_meta_model::{MaterializedViewLogTableName, MaterializedViewLogTableNamePrefix};
    use astersql_parser_mysql::r#const::MaxTableNameLength;

    for ascii in [true, false] {
        let f = super::normal_ddl_fixture::Fixture::new();
        super::BootstrapCanonicalDomain(f.domain.clone()).unwrap();
        let session = super::ConcreteSession::new(f.domain.clone());
        query(&session, "USE test");
        query(&session, "SET tidb_mview_enable=ON");
        let prefix = MaterializedViewLogTableNamePrefix;
        let limit = MaxTableNameLength - prefix.chars().count();
        let base = if ascii {
            "t".repeat(MaxTableNameLength)
        } else {
            "表".repeat(limit)
        };
        let expected = format!(
            "{prefix}{}",
            if ascii {
                "t".repeat(limit)
            } else {
                base.clone()
            }
        );
        assert_eq!(
            MaterializedViewLogTableName(&astersql_meta_model::ast::NewCIStr(&base)).O,
            expected
        );
        query(
            &session,
            &format!("create table `{base}` (id int primary key)"),
        );
        query(
            &session,
            &format!("create materialized view log on `{base}` (id)"),
        );
        let lookup = format!(
            "select table_name from information_schema.tables where table_schema='test' and table_name='{expected}'"
        );
        assert_eq!(query(&session, &lookup), vec![vec![expected.clone()]]);
        let longer = format!("{base}表");
        if ascii {
            query(&session, &format!("insert into `{base}` values (1)"));
            assert_eq!(
                query(
                    &session,
                    &format!("select id, `_MLOG$_DML_TYPE`, `_MLOG$_OLD_NEW` from `{expected}`")
                ),
                vec![vec!["1", "I", "1"]]
            );
        } else {
            assert_eq!(
                MaterializedViewLogTableName(&astersql_meta_model::ast::NewCIStr(&longer)).O,
                expected
            );
            query(&session, &format!("create table `{longer}` (id int)"));
            let err = session
                .execute(&format!("create materialized view log on `{longer}` (id)"))
                .err()
                .unwrap();
            assert!(err.to_string().contains("already exists"), "{err}");
        }
        let log = f.domain.table_by_name("test", &expected).unwrap();
        let mut job = drop_job(
            JobVersion::V2,
            ACTION_DROP_MATERIALIZED_VIEW_LOG,
            f.db,
            log.ID,
            &expected,
        );
        install_job(&f, &mut job);
        for state in [
            SchemaState::WriteOnly,
            SchemaState::DeleteOnly,
            SchemaState::None,
        ] {
            run(&f, &mut job).unwrap();
            assert_eq!(job.schema_state, state, "{:?}", job.error);
        }
        assert_eq!(job.state, JobState::Done);
        assert!(f.reader().get_table(f.db, log.ID).unwrap().is_none());
        f.domain.refresh_materialized_view_metadata().unwrap();
        assert!(query(&session, &lookup).is_empty());
        if !ascii {
            query(
                &session,
                &format!("create materialized view log on `{longer}` (id)"),
            );
            assert_eq!(query(&session, &lookup), vec![vec![expected]]);
        }
    }
}

#[test]
fn create_mlog_accepts_current_date_schedule() {
    use super::mview_refresh_test::query;
    let f = super::normal_ddl_fixture::Fixture::new();
    super::BootstrapCanonicalDomain(f.domain.clone()).unwrap();
    let session = super::ConcreteSession::new(f.domain.clone());
    query(&session, "USE test");
    query(&session, "SET tidb_mview_enable=ON");
    query(&session, "create table t_current_date_schedule (a int)");
    query(
        &session,
        "create materialized view log on t_current_date_schedule (a) purge start with current_date next date_add(now(), interval 1 hour)",
    );
    let table = f
        .domain
        .table_by_name("test", "$mlog$t_current_date_schedule")
        .unwrap();
    let info = table.MaterializedViewLog.as_ref().unwrap();
    assert!(!info.PurgeStartWith.is_empty());
    assert!(!info.PurgeNext.is_empty());
}

#[test]
fn output_mlog_worker_rechecks_drop() {
    let (fixture, mut view, create) = setup(JobVersion::V2);
    view.State = SchemaState::Public;
    let mut job = drop_job(
        JobVersion::V2,
        ACTION_DROP_MATERIALIZED_VIEW,
        create.schema_id,
        view.ID,
        &view.Name.L,
    );
    view.MaterializedViewBase = Some(astersql_meta_model::MaterializedViewBaseInfo {
        MLogID: 99,
        ..Default::default()
    });
    seed(&fixture, &view);
    install_job(&fixture, &mut job);
    run(&fixture, &mut job).unwrap();
    assert_eq!(job.state, JobState::Cancelled);
    assert!(
        job.error
            .unwrap()
            .contains("DROP MATERIALIZED VIEW with materialized view log")
    );
    assert_eq!(
        fixture
            .reader()
            .get_table(create.schema_id, view.ID)
            .unwrap()
            .unwrap()
            .State,
        SchemaState::Public
    );
}
