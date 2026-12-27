// Copyright 2026 AsterSQL.

use crate::import_into::*;
use astersql_dxf_framework_proto as proto;
use astersql_dxf_framework_storage as storage;
use astersql_dxf_importinto::{taskinfo::TaskMeta, taskkey::ForJob as TaskKey};
use astersql_errors as errors;
use astersql_executor_importer as importer;
use astersql_meta_model as model;
use astersql_parser_ast as ast;
use std::sync::{Arc, Mutex};

static DEPLOY_MODE_TEST_LOCK: Mutex<()> = Mutex::new(());

struct RecordingBackend(Arc<Mutex<Vec<String>>>);

struct CapturingSubmissionService(Arc<Mutex<Vec<(usize, i32, proto::PrepareMode)>>>);

impl TaskSubmissionService for CapturingSubmissionService {
    fn CreateJobAndTask(
        &self,
        task_meta: &TaskMeta,
        extra: proto::ExtraParams,
        thread_count: i32,
        max_node_count: i32,
    ) -> Result<SubmittedTask, errors::SharedError> {
        assert_eq!(extra.ManualRecovery, task_meta.Plan.ManualRecovery);
        assert_eq!(task_meta.Stmt, "import");
        assert_eq!(task_meta.JobID, 0);
        self.0
            .lock()
            .unwrap()
            .push((task_meta.Plan.ThreadCnt, max_node_count, extra.PrepareMode));
        assert_eq!(
            thread_count,
            if extra.PrepareMode == proto::PrepareModeRequired {
                1
            } else {
                task_meta.Plan.ThreadCnt as i32
            }
        );
        Ok(SubmittedTask {
            JobID: 11,
            TaskID: 42,
            TaskKey: TaskKey(11),
        })
    }
}

impl storage::SQLBackend for RecordingBackend {
    fn alter_table_mode_for_import(
        &self,
        database_id: i64,
        table_id: i64,
    ) -> Result<(), storage::Error> {
        self.0
            .lock()
            .unwrap()
            .push(format!("alter mode {database_id} {table_id}"));
        Ok(())
    }

    fn execute(
        &self,
        sql: &str,
        _args: Vec<storage::Value>,
    ) -> Result<storage::SQLResult, storage::Error> {
        self.0.lock().unwrap().push(sql.to_owned());
        let rows = if sql == "SELECT LAST_INSERT_ID();" {
            vec![storage::chunk::Row::new(vec![11_i64.into()])]
        } else if sql == "select @@last_insert_id" {
            vec![storage::chunk::Row::new(vec![42_i64.into()])]
        } else if sql.starts_with("select host, role, cpu_count") {
            vec![storage::chunk::Row::new(vec![
                "host".into(),
                "background".into(),
                8_i64.into(),
            ])]
        } else if sql.contains("from mysql.tidb_global_task t where id = %?") {
            vec![storage::chunk::Row::new(vec![
                42_i64.into(),
                TaskKey(11).into(),
                "ImportInto".into(),
                "pending".into(),
                0_i64.into(),
                0_i64.into(),
                1_i64.into(),
                storage::Value::Time(SystemTime::UNIX_EPOCH),
                "scope".into(),
                1_i64.into(),
                storage::Value::Json("{}".into()),
                "".into(),
            ])]
        } else {
            vec![]
        };
        Ok(storage::SQLResult {
            rows,
            affected_rows: 1,
        })
    }
}

struct RecordingTableMode(Arc<Mutex<Vec<String>>>);

impl ClassicTableModeChanger for RecordingTableMode {
    fn AlterTableModeForImport(
        &self,
        _session: &storage::sessionctx::Context,
        database_id: i64,
        table_id: i64,
    ) -> Result<(), errors::SharedError> {
        self.0
            .lock()
            .unwrap()
            .push(format!("alter mode {database_id} {table_id}"));
        Ok(())
    }
}

struct FailingTableMode;

impl ClassicTableModeChanger for FailingTableMode {
    fn AlterTableModeForImport(
        &self,
        _session: &storage::sessionctx::Context,
        _database_id: i64,
        _table_id: i64,
    ) -> Result<(), errors::SharedError> {
        Err(errors::New("DDL table mode failed"))
    }
}

#[test]
fn classic_submission_creates_job_changes_table_mode_and_task_in_one_transaction() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session =
        storage::sessionctx::Context::with_backend(Arc::new(RecordingBackend(calls.clone())));
    let manager = storage::NewTaskManager(storage::util::SessionPool::new(session));
    let service = StorageTaskSubmissionService::WithManagers(
        false,
        Arc::new(StorageSessionTableModeChanger),
        manager.clone(),
        manager,
        "scope".into(),
        true,
    );
    let table = model::TableInfo {
        ID: 7,
        Name: ast::NewCIStr("t"),
        ..Default::default()
    };
    let mut plan = importer::Plan {
        DBName: "db".into(),
        DBID: 3,
        TableInfo: Some(Arc::new(table)),
        ThreadCnt: 1,
        MaxNodeCnt: 1,
        ..Default::default()
    };
    let submitted = SubmitImportTask(&service, &mut plan, "IMPORT INTO db.t FROM 'file'").unwrap();
    assert_eq!(
        (submitted.JobID, submitted.TaskID, submitted.TaskKey),
        (11, 42, TaskKey(11))
    );
    let calls = calls.lock().unwrap();
    let begin = calls.iter().position(|sql| sql == "begin").unwrap();
    let job = calls
        .iter()
        .position(|sql| sql.starts_with("INSERT INTO mysql.tidb_import_jobs"))
        .unwrap();
    let mode = calls
        .iter()
        .position(|sql| sql == "alter mode 3 7")
        .unwrap();
    let task = calls
        .iter()
        .position(|sql| sql.starts_with("insert into mysql.tidb_global_task"))
        .unwrap();
    let commit = calls.iter().position(|sql| sql == "commit").unwrap();
    assert!(begin < job && job < mode && mode < task && task < commit);
    assert_eq!(calls.iter().filter(|sql| *sql == "begin").count(), 1);
}

#[test]
fn classic_ddl_failure_rolls_back_job_without_creating_task() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session =
        storage::sessionctx::Context::with_backend(Arc::new(RecordingBackend(calls.clone())));
    let manager = storage::NewTaskManager(storage::util::SessionPool::new(session));
    let service = StorageTaskSubmissionService::WithManagers(
        false,
        Arc::new(FailingTableMode),
        manager.clone(),
        manager,
        "scope".into(),
        true,
    );
    let table = model::TableInfo {
        ID: 7,
        Name: ast::NewCIStr("t"),
        ..Default::default()
    };
    let mut plan = importer::Plan {
        DBName: "db".into(),
        DBID: 3,
        TableInfo: Some(Arc::new(table)),
        ThreadCnt: 1,
        MaxNodeCnt: 1,
        ..Default::default()
    };
    let error = SubmitImportTask(&service, &mut plan, "import").unwrap_err();
    assert!(error.to_string().contains("DDL table mode failed"));
    let calls = calls.lock().unwrap();
    assert!(calls.iter().any(|sql| sql == "rollback"));
    assert!(
        !calls
            .iter()
            .any(|sql| sql.starts_with("insert into mysql.tidb_global_task"))
    );
}

#[test]
fn user_keyspace_submission_commits_job_before_dxf_service_transaction() {
    let local_calls = Arc::new(Mutex::new(Vec::new()));
    let dxf_calls = Arc::new(Mutex::new(Vec::new()));
    let local_session =
        storage::sessionctx::Context::with_backend(Arc::new(RecordingBackend(local_calls.clone())));
    let dxf_session =
        storage::sessionctx::Context::with_backend(Arc::new(RecordingBackend(dxf_calls.clone())));
    let local_manager = storage::NewTaskManager(storage::util::SessionPool::new(local_session));
    let dxf_manager = storage::NewTaskManager(storage::util::SessionPool::new(dxf_session));
    let service = StorageTaskSubmissionService::WithManagers(
        true,
        Arc::new(RecordingTableMode(local_calls.clone())),
        local_manager,
        dxf_manager,
        "dxf_service".into(),
        false,
    );
    let table = model::TableInfo {
        ID: 7,
        Name: ast::NewCIStr("t"),
        ..Default::default()
    };
    let mut plan = importer::Plan {
        DBName: "db".into(),
        DBID: 3,
        TableInfo: Some(Arc::new(table)),
        ThreadCnt: 1,
        MaxNodeCnt: 1,
        ..Default::default()
    };
    let submitted = SubmitImportTask(&service, &mut plan, "import").unwrap();
    assert_eq!((submitted.JobID, submitted.TaskID), (11, 42));
    let local = local_calls.lock().unwrap();
    let dxf = dxf_calls.lock().unwrap();
    assert!(
        local
            .iter()
            .any(|sql| sql.starts_with("INSERT INTO mysql.tidb_import_jobs"))
    );
    assert!(
        !local
            .iter()
            .any(|sql| sql.starts_with("insert into mysql.tidb_global_task"))
    );
    assert!(
        dxf.iter()
            .any(|sql| sql.starts_with("insert into mysql.tidb_global_task"))
    );
    assert_eq!(local.iter().filter(|sql| *sql == "begin").count(), 1);
    assert_eq!(dxf.iter().filter(|sql| *sql == "begin").count(), 1);
    assert!(local.iter().any(|sql| sql == "commit"));
    assert!(dxf.iter().any(|sql| sql == "commit"));
}

#[test]
fn async_prepare_keeps_task_meta_copy_and_mutates_caller_plan_like_go() {
    let _guard = DEPLOY_MODE_TEST_LOCK.lock().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = CapturingSubmissionService(calls.clone());
    let table = model::TableInfo {
        ID: 7,
        Name: ast::NewCIStr("t"),
        ..Default::default()
    };
    let mut plan = importer::Plan {
        TableInfo: Some(Arc::new(table)),
        ThreadCnt: 8,
        ManualRecovery: true,
        MaxNodeCnt: 4,
        CloudStorageURI: "s3://bucket/path".into(),
        ..Default::default()
    };
    let async_prepare = importer::ShouldUseAsyncPrepare(Some(&plan));
    SubmitImportTask(&service, &mut plan, "import").unwrap();
    let captured = calls.lock().unwrap()[0];
    assert_eq!(captured.0, 8);
    if async_prepare {
        assert_eq!((plan.ThreadCnt, plan.MaxNodeCnt), (1, 1));
        assert_eq!(captured.1, 1);
        assert_eq!(captured.2, proto::PrepareModeRequired);
    } else {
        assert_eq!((plan.ThreadCnt, plan.MaxNodeCnt), (8, 4));
        assert_eq!(captured.1, 4);
        assert_eq!(captured.2, proto::PrepareModeDisabled);
    }
}

#[test]
fn starter_global_sort_uses_synchronous_prepare() {
    if astersql_config_kerneltype::IsClassic() {
        return;
    }

    let _guard = DEPLOY_MODE_TEST_LOCK.lock().unwrap();
    let original_mode = astersql_config_deploymode::Get();
    struct RestoreDeployMode(astersql_config_deploymode::Mode);
    impl Drop for RestoreDeployMode {
        fn drop(&mut self) {
            astersql_config_deploymode::Set(self.0).unwrap();
        }
    }
    let _restore = RestoreDeployMode(original_mode);

    let mut global_sort_plan = importer::Plan {
        TableInfo: Some(Arc::new(model::TableInfo {
            ID: 7,
            Name: ast::NewCIStr("t"),
            ..Default::default()
        })),
        ThreadCnt: 4,
        MaxNodeCnt: 2,
        CloudStorageURI: "s3://bucket/path".into(),
        ..Default::default()
    };

    astersql_config_deploymode::Set(astersql_config_deploymode::Premium).unwrap();
    assert!(importer::ShouldUseAsyncPrepare(Some(&global_sort_plan)));
    astersql_config_deploymode::Set(astersql_config_deploymode::PremiumReserved).unwrap();
    assert!(importer::ShouldUseAsyncPrepare(Some(&global_sort_plan)));
    global_sort_plan.QuerySource = Some(Arc::new(importer::QuerySource {
        ReadTS: 1,
        SchemaVersion: 1,
        EncodeTimestamp: 1,
        Tables: Vec::new(),
        SessionStates: Default::default(),
        InMViewMaintenance: true,
    }));
    assert!(!importer::ShouldUseAsyncPrepare(Some(&global_sort_plan)));
    global_sort_plan.QuerySource = None;
    astersql_config_deploymode::Set(astersql_config_deploymode::Starter).unwrap();
    assert!(!importer::ShouldUseAsyncPrepare(Some(&global_sort_plan)));

    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = CapturingSubmissionService(calls.clone());
    SubmitImportTask(&service, &mut global_sort_plan, "import").unwrap();
    assert_eq!(
        (global_sort_plan.ThreadCnt, global_sort_plan.MaxNodeCnt),
        (4, 2)
    );
    assert_eq!(calls.lock().unwrap()[0], (4, 2, proto::PrepareModeDisabled));
}

#[cfg(feature = "nextgen")]
mod nextgen_submission_tests {
    use super::*;

    struct KeyspaceBackend(Arc<Mutex<Vec<(String, Vec<storage::Value>)>>>);

    impl storage::SQLBackend for KeyspaceBackend {
        fn execute(
            &self,
            sql: &str,
            args: Vec<storage::Value>,
        ) -> Result<storage::SQLResult, storage::Error> {
            self.0.lock().unwrap().push((sql.to_owned(), args));
            let rows = if sql == "SELECT LAST_INSERT_ID();" {
                vec![storage::chunk::Row::new(vec![11_i64.into()])]
            } else if sql == "select @@last_insert_id" {
                vec![storage::chunk::Row::new(vec![42_i64.into()])]
            } else if sql.starts_with("select host, role, cpu_count") {
                vec![storage::chunk::Row::new(vec![
                    "host".into(),
                    "background".into(),
                    8_i64.into(),
                ])]
            } else if sql.contains("from mysql.tidb_global_task t where id = %?") {
                vec![storage::chunk::Row::new(vec![
                    42_i64.into(),
                    TaskKey(11).into(),
                    "ImportInto".into(),
                    "pending".into(),
                    0_i64.into(),
                    0_i64.into(),
                    1_i64.into(),
                    storage::Value::Time(SystemTime::UNIX_EPOCH),
                    "scope".into(),
                    1_i64.into(),
                    storage::Value::Json("{}".into()),
                    "".into(),
                ])]
            } else {
                vec![]
            };
            Ok(storage::SQLResult {
                rows,
                affected_rows: 1,
            })
        }
    }

    fn manager(calls: Arc<Mutex<Vec<(String, Vec<storage::Value>)>>>) -> storage::TaskManager {
        let session = storage::sessionctx::Context::with_backend(Arc::new(KeyspaceBackend(calls)));
        storage::NewTaskManager(storage::util::SessionPool::new(session))
    }

    fn plan(global_sort: bool) -> importer::Plan {
        importer::Plan {
            TableInfo: Some(Arc::new(model::TableInfo {
                ID: 7,
                Name: ast::NewCIStr("t"),
                ..Default::default()
            })),
            Parameters: Some(importer::ImportParameters::default()),
            ThreadCnt: if global_sort { 16 } else { 1 },
            MaxNodeCnt: if global_sort { 8 } else { 1 },
            CloudStorageURI: if global_sort {
                "local:///tmp/prepare-mode-sort".into()
            } else {
                String::new()
            },
            ..Default::default()
        }
    }

    fn inserted_rows(calls: &Arc<Mutex<Vec<(String, Vec<storage::Value>)>>>, table: &str) -> usize {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(sql, _)| {
                sql.to_ascii_lowercase()
                    .starts_with(&format!("insert into mysql.{table}"))
            })
            .count()
    }

    #[test]
    fn TestSubmitImportTaskNextgen() {
        let _guard = DEPLOY_MODE_TEST_LOCK.lock().unwrap();
        let sys = Arc::new(Mutex::new(Vec::new()));
        let user = Arc::new(Mutex::new(Vec::new()));
        let sys_manager = manager(sys.clone());
        let user_manager = manager(user.clone());
        let table_mode = Arc::new(StorageSessionTableModeChanger);

        let system_service = StorageTaskSubmissionService::WithManagers(
            false,
            table_mode.clone(),
            sys_manager.clone(),
            sys_manager.clone(),
            "dxf_service".into(),
            false,
        );
        let submitted = SubmitImportTask(
            &system_service,
            &mut plan(false),
            "import into t from '/path/to/file'",
        )
        .unwrap();
        assert_eq!((submitted.JobID, submitted.TaskID), (11, 42));
        assert_eq!(inserted_rows(&sys, "tidb_import_jobs"), 1);
        assert_eq!(inserted_rows(&sys, "tidb_global_task"), 1);
        assert_eq!(inserted_rows(&user, "tidb_import_jobs"), 0);
        assert_eq!(inserted_rows(&user, "tidb_global_task"), 0);

        sys.lock().unwrap().clear();
        let user_service = StorageTaskSubmissionService::WithManagers(
            true,
            table_mode.clone(),
            user_manager,
            sys_manager.clone(),
            "dxf_service".into(),
            false,
        );
        SubmitImportTask(
            &user_service,
            &mut plan(false),
            "import into t from '/path/to/file'",
        )
        .unwrap();
        assert_eq!(inserted_rows(&user, "tidb_import_jobs"), 1);
        assert_eq!(inserted_rows(&user, "tidb_global_task"), 0);
        assert_eq!(inserted_rows(&sys, "tidb_global_task"), 1);
        assert_eq!(inserted_rows(&sys, "tidb_import_jobs"), 0);

        sys.lock().unwrap().clear();
        let mut global_plan = plan(true);
        SubmitImportTask(
            &system_service,
            &mut global_plan,
            "import into t from 's3://bucket/test.csv'",
        )
        .unwrap();
        assert_eq!((global_plan.ThreadCnt, global_plan.MaxNodeCnt), (1, 1));
        assert_eq!(inserted_rows(&sys, "tidb_import_jobs"), 1);
        assert_eq!(inserted_rows(&sys, "tidb_global_task"), 1);
        let task_insert = sys
            .lock()
            .unwrap()
            .iter()
            .find(|(sql, _)| sql.starts_with("insert into mysql.tidb_global_task"))
            .cloned()
            .unwrap();
        assert_eq!(task_insert.1[4], storage::Value::Int(1));
        assert_eq!(task_insert.1[8], storage::Value::Int(1));
        assert!(
            task_insert
                .1
                .iter()
                .any(|value| *value == storage::Value::Json("{\"prepare_mode\":1}".into()))
        );
    }
}
