// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
// `IMPORT INTO` 列赋值表达式可选属性校验的单元测试。
//
// `IMPORT INTO`：将外部数据批量导入表；列赋值中的标量函数
// 只能依赖编码上下文已提供的可选属性位。

use crate::import_into::{ImportExpression, checkExprWithProvidedProps};
#[derive(Clone)]
/// 测试用表达式树节点，实现 `ImportExpression`。
struct Expr {
    name: Option<&'static str>,
    required: u64,
    children: Vec<Expr>,
}
impl ImportExpression for Expr {
    fn scalar_function_name(&self) -> Option<&str> {
        self.name
    }
    fn required_optional_properties(&self) -> u64 {
        self.required
    }
    fn children(&self) -> &[Self] {
        &self.children
    }
}
#[test]
/// 验证属性位不足时递归报错指向子函数，位足够时通过。
fn import_assignments_reject_unsupported_optional_properties_recursively() {
    let expr = Expr {
        name: Some("parent"),
        required: 1,
        children: vec![Expr {
            name: Some("child"),
            required: 2,
            children: vec![],
        }],
    };
    assert_eq!(checkExprWithProvidedProps(3, &expr, 3), Ok(()));
    let error = checkExprWithProvidedProps(3, &expr, 1).unwrap_err();
    assert_eq!(error.function_name, "child");
    assert_eq!(error.assignment_index, 3);
}

#[test]
/// Mirrors Go's assignment matrix: supported functions pass, while the first
/// unsupported scalar reports its exact normalized name and assignment index.
fn import_assignment_validation_matches_go_error_contract() {
    let cases = [
        ("setvar", 0usize),
        ("current_user", 0),
        ("current_role", 0),
        ("connection_id", 0),
        ("tidb_is_ddl_owner", 1),
        ("sleep", 0),
        ("last_insert_id", 0),
    ];

    for (name, index) in cases {
        let expression = Expr {
            name: Some(name),
            required: 1,
            children: vec![],
        };
        let error = checkExprWithProvidedProps(index, &expression, 0).unwrap_err();
        assert_eq!(error.function_name, name);
        assert_eq!(error.assignment_index, index);
        assert_eq!(
            error.to_string(),
            format!(
                "FUNCTION {name} is not supported in IMPORT INTO column assignment, index {index}"
            )
        );
    }

    let supported = Expr {
        name: Some("concat"),
        required: 0,
        children: vec![Expr {
            name: Some("getvar"),
            required: 0,
            children: vec![],
        }],
    };
    assert_eq!(checkExprWithProvidedProps(0, &supported, 0), Ok(()));

    // UNCOMPRESS may consult session variables for memory tracking when they
    // are available, but does not require them. IMPORT INTO therefore accepts
    // the same nested UNCOMPRESS(COMPRESS(@raw)) shape as Go with no props.
    let compression_round_trip = Expr {
        name: Some("uncompress"),
        required: 0,
        children: vec![Expr {
            name: Some("compress"),
            required: 0,
            children: vec![Expr {
                name: Some("getvar"),
                required: 0,
                children: vec![],
            }],
        }],
    };
    assert_eq!(
        checkExprWithProvidedProps(0, &compression_round_trip, 0),
        Ok(())
    );
}

#[test]
/// Go intentionally descends only through ScalarFunction nodes; constants and
/// other expression kinds have no scalar arguments to validate.
fn non_scalar_expression_does_not_descend_into_children() {
    let expression = Expr {
        name: None,
        required: 0,
        children: vec![Expr {
            name: Some("setvar"),
            required: 1,
            children: vec![],
        }],
    };
    assert_eq!(checkExprWithProvidedProps(0, &expression, 0), Ok(()));
}

#[cfg(feature = "nextgen")]
#[test]
fn dangling_import_job_cancellation_preserves_state_guards_on_real_sql() {
    use astersql_dxf_importinto::scheduler::{ImportJobJsonCodec, withImportJobSession};
    use astersql_executor_importer as importer;
    let (_domain, session) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let manager = session.ImportTaskManager().unwrap();
    let create = || {
        let mut id = 0;
        withImportJobSession(&manager, |executor| {
            id = importer::CreateJob(
                executor,
                &ImportJobJsonCodec,
                "test",
                "t",
                8,
                "root@%",
                "",
                &importer::ImportParameters {
                    Format: "csv".into(),
                    FileLocation: "s3://bucket/file.csv".into(),
                    ..Default::default()
                },
                123,
            )?;
            Ok(())
        })
        .unwrap();
        id
    };
    let pending = create();
    crate::import_into_storage::cancelAndWaitImportJobInStorage(
        &Default::default(),
        pending,
        &manager,
        &manager,
    )
    .unwrap();
    withImportJobSession(&manager, |executor| {
        let job = importer::GetJob(executor, &ImportJobJsonCodec, pending, "root@%", true)?;
        assert!(job.IsCancelled());
        assert_eq!(job.ErrorMessage, "cancelled by user");
        assert!(job.StartTime.IsZero());
        assert!(job.EndTime.IsZero());
        assert_eq!(importer::GetActiveJobCnt(executor, "test", "t")?, 0);
        Ok(())
    })
    .unwrap();
    assert!(
        crate::import_into_storage::cancelDanglingImportJob(&manager, pending)
            .unwrap_err()
            .to_string()
            .contains("job state changed during cancel")
    );
    let running = create();
    withImportJobSession(&manager, |executor| {
        importer::StartJob(executor, running, importer::JobStepImporting)
    })
    .unwrap();
    assert!(
        crate::import_into_storage::cancelAndWaitImportJobInStorage(
            &Default::default(),
            running,
            &manager,
            &manager
        )
        .unwrap_err()
        .to_string()
        .contains("job state changed during cancel")
    );
    withImportJobSession(&manager, |executor| {
        let job = importer::GetJob(executor, &ImportJobJsonCodec, running, "root@%", true)?;
        assert_eq!(job.Status, importer::JobStatusRunning);
        assert_eq!(job.Step, importer::JobStepImporting);
        assert!(!job.IsCancelled());
        assert!(job.ErrorMessage.is_empty());
        assert_eq!(importer::GetActiveJobCnt(executor, "test", "t")?, 1);
        Ok(())
    })
    .unwrap();
    manager
        .WithNewSession(|session| {
            let mut executor = astersql_dxf_importinto::scheduler::ImportJobStorageSession {
                executor: session.GetSQLExecutor(),
            };
            importer::CancelJob(&mut executor, running)
                .map_err(astersql_dxf_framework_storage::Error::new)?;
            assert_eq!(session.GetSessionVars().StmtCtx.AffectedRows(), 1);
            importer::CancelJob(&mut executor, running)
                .map_err(astersql_dxf_framework_storage::Error::new)?;
            assert_eq!(session.GetSessionVars().StmtCtx.AffectedRows(), 0);
            assert_eq!(
                importer::GetActiveJobCnt(&mut executor, "test", "t").unwrap(),
                0
            );
            Ok(())
        })
        .unwrap();
}

#[cfg(feature = "nextgen")]
#[test]
fn user_keyspace_job_cancelled_before_task_commit_stops_admission() {
    use crate::import_into::{
        StorageSessionTableModeChanger, StorageTaskSubmissionService, SubmitImportTask,
    };
    use astersql_dxf_importinto::scheduler::{
        ImportJobJsonCodec, checkImportJobNotCancelled, withImportJobSession,
    };
    use astersql_executor_importer as importer;
    use std::sync::Arc;
    let (_user_domain, user) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let (_sys_domain, system) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let user_manager = user.ImportTaskManager().unwrap();
    let sys_manager = system.ImportTaskManager().unwrap();
    sys_manager
        .InitMeta((), ":4000".into(), "dxf_service".into())
        .unwrap();
    let service = StorageTaskSubmissionService::WithManagers(
        true,
        Arc::new(StorageSessionTableModeChanger),
        user_manager.clone(),
        sys_manager.clone(),
        "dxf_service".into(),
        false,
    )
    .WithAfterUserJobCreated(Arc::new({
        let user_manager = user_manager.clone();
        let sys_manager = sys_manager.clone();
        move |id| {
            assert_eq!(
                sys_manager
                    .GetTaskBaseByKeyWithHistory((), astersql_dxf_importinto::taskkey::ForJob(id))
                    .unwrap_err(),
                astersql_dxf_framework_storage::ErrTaskNotFound
            );
            crate::import_into_storage::cancelAndWaitImportJobInStorage(
                &Default::default(),
                id,
                &sys_manager,
                &user_manager,
            )
            .unwrap();
        }
    }));
    let mut plan = importer::Plan {
        DBName: "test".into(),
        DBID: 7,
        User: "root@%".into(),
        Keyspace: "keyspace_cancel".into(),
        ThreadCnt: 1,
        MaxNodeCnt: 1,
        TableInfo: Some(Arc::new(astersql_meta_model::TableInfo {
            ID: 8,
            Name: astersql_parser_ast::NewCIStr("t"),
            ..Default::default()
        })),
        Parameters: Some(importer::ImportParameters {
            Format: "csv".into(),
            FileLocation: "gs://bucket/data.csv".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let task = SubmitImportTask(
        &service,
        &mut plan,
        "IMPORT INTO test.t FROM 'gs://bucket/data.csv'",
    )
    .unwrap();
    assert!(
        sys_manager
            .GetTaskBaseByKeyWithHistory((), task.TaskKey.clone())
            .is_ok()
    );
    assert_eq!(
        user_manager
            .GetTaskBaseByKeyWithHistory((), task.TaskKey)
            .unwrap_err(),
        astersql_dxf_framework_storage::ErrTaskNotFound
    );
    assert_eq!(
        checkImportJobNotCancelled(&Default::default(), &user_manager, task.JobID)
            .unwrap_err()
            .to_string(),
        format!("import job {} cancelled by user", task.JobID)
    );
    withImportJobSession(&user_manager, |executor| {
        let job = importer::GetJob(executor, &ImportJobJsonCodec, task.JobID, "", true)?;
        assert!(job.IsCancelled());
        assert!(job.Step.is_empty());
        assert_eq!(importer::GetActiveJobCnt(executor, "test", "t")?, 0);
        Ok(())
    })
    .unwrap();
}

#[cfg(feature = "nextgen")]
#[test]
fn task_started_after_probe_miss_cannot_cancel_a_running_job() {
    use astersql_dxf_framework_storage as storage;
    use astersql_dxf_importinto::scheduler::{ImportJobJsonCodec, withImportJobSession};
    use astersql_executor_importer as importer;
    let (_domain, session) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let manager = session.ImportTaskManager().unwrap();
    manager.InitMeta((), ":4000".into(), "".into()).unwrap();
    let mut id = 0;
    withImportJobSession(&manager, |executor| {
        id = importer::CreateJob(
            executor,
            &ImportJobJsonCodec,
            "test",
            "t",
            8,
            "root@%",
            "",
            &importer::ImportParameters {
                Format: "csv".into(),
                ..Default::default()
            },
            123,
        )?;
        Ok(())
    })
    .unwrap();
    let key = astersql_dxf_importinto::taskkey::ForJob(id);
    let error = crate::import_into_storage::cancelImportJobWithFallbackHook(
        &Default::default(),
        id,
        &manager,
        &manager,
        || {
            manager
                .CreateTask(
                    (),
                    key.clone(),
                    storage::proto::ImportInto,
                    "".into(),
                    1,
                    "".into(),
                    1,
                    storage::proto::ExtraParams::default(),
                    b"{}".to_vec(),
                )
                .unwrap();
            let task = manager.GetTaskByKeyWithHistory((), key.clone()).unwrap();
            manager
                .SwitchTaskStep(
                    (),
                    task,
                    storage::proto::TaskStateRunning,
                    astersql_dxf_framework_proto::ImportStepEncodeAndSort,
                    vec![],
                )
                .unwrap();
            withImportJobSession(&manager, |executor| {
                importer::StartJob(executor, id, importer::JobStepGlobalSorting)
            })
            .unwrap();
        },
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "job state changed during cancel, please try again later"
    );
    assert_eq!(
        manager.GetTaskBaseByKeyWithHistory((), key).unwrap().State,
        storage::proto::TaskStateRunning
    );
    withImportJobSession(&manager, |executor| {
        let job = importer::GetJob(executor, &ImportJobJsonCodec, id, "", true)?;
        assert_eq!(job.Status, importer::JobStatusRunning);
        assert_eq!(job.Step, importer::JobStepGlobalSorting);
        assert!(job.ErrorMessage.is_empty());
        assert_eq!(importer::GetActiveJobCnt(executor, "test", "t")?, 1);
        Ok(())
    })
    .unwrap();
}

#[cfg(feature = "nextgen")]
#[test]
fn failed_task_probe_does_not_cancel_import_job() {
    use astersql_dxf_framework_storage as storage;
    use std::sync::Arc;
    struct Failure;
    impl storage::SQLBackend for Failure {
        fn execute(
            &self,
            _: &str,
            _: Vec<storage::Value>,
        ) -> Result<storage::SQLResult, storage::Error> {
            Err(storage::Error::new("task lookup unavailable"))
        }
    }
    let tasks = storage::NewTaskManager(storage::util::SessionPool::with_factory(|| {
        Ok(storage::sessionctx::Context::with_backend(Arc::new(
            Failure,
        )))
    }));
    let jobs = storage::NewTaskManager(storage::util::SessionPool::with_factory(|| {
        panic!("lookup failure touched job")
    }));
    assert_eq!(
        crate::import_into_storage::cancelAndWaitImportJobInStorage(
            &Default::default(),
            41,
            &tasks,
            &jobs,
        )
        .unwrap_err()
        .to_string(),
        "task lookup unavailable"
    );
}

#[cfg(feature = "nextgen")]
#[test]
fn archived_reverted_task_does_not_cancel_pending_user_job() {
    use astersql_dxf_framework_storage as storage;
    use astersql_dxf_importinto::scheduler::{ImportJobJsonCodec, withImportJobSession};
    use astersql_executor_importer as importer;
    let (_user_domain, user) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let (_sys_domain, system) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let jobs = user.ImportTaskManager().unwrap();
    let tasks = system.ImportTaskManager().unwrap();
    tasks
        .InitMeta((), ":4000".into(), "dxf_service".into())
        .unwrap();
    let mut id = 0;
    withImportJobSession(&jobs, |executor| {
        id = importer::CreateJob(
            executor,
            &ImportJobJsonCodec,
            "test",
            "t",
            8,
            "root@%",
            "",
            &importer::ImportParameters::default(),
            123,
        )?;
        Ok(())
    })
    .unwrap();
    let key = astersql_dxf_importinto::taskkey::ForJob(id);
    let task_id = tasks
        .CreateTask(
            (),
            key.clone(),
            storage::proto::ImportInto,
            "".into(),
            1,
            "".into(),
            0,
            Default::default(),
            b"{}".to_vec(),
        )
        .unwrap();
    // As in Go, bypass scheduler OnDone to isolate existence from cancellability.
    tasks
        .RevertTask(
            (),
            task_id,
            storage::proto::TaskStatePending,
            storage::Error::new("already reverted"),
        )
        .unwrap();
    tasks.RevertedTask((), task_id).unwrap();
    tasks
        .TransferTasks2History((), vec![tasks.GetTaskByID((), task_id).unwrap()])
        .unwrap();
    assert_eq!(
        tasks.GetTaskByKey((), key.clone()).unwrap_err(),
        storage::ErrTaskNotFound
    );
    crate::import_into_storage::cancelAndWaitImportJobInStorage(
        &Default::default(),
        id,
        &tasks,
        &jobs,
    )
    .unwrap();
    assert_eq!(
        tasks.GetTaskBaseByKeyWithHistory((), key).unwrap().State,
        storage::proto::TaskStateReverted
    );
    withImportJobSession(&jobs, |executor| {
        let job = importer::GetJob(executor, &ImportJobJsonCodec, id, "", true)?;
        assert_eq!(job.Status, importer::jobStatusPending);
        assert!(job.ErrorMessage.is_empty());
        Ok(())
    })
    .unwrap();
}

#[cfg(feature = "nextgen")]
#[test]
fn task_committed_after_lookup_miss_does_not_delay_pending_job_cancel() {
    use astersql_dxf_framework_storage as storage;
    use astersql_dxf_importinto::scheduler::{ImportJobJsonCodec, withImportJobSession};
    use astersql_executor_importer as importer;
    let (_user_domain, user) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let (_sys_domain, system) = astersql_session::runtime::CreateAnalyzeSession().unwrap();
    let jobs = user.ImportTaskManager().unwrap();
    let tasks = system.ImportTaskManager().unwrap();
    tasks
        .InitMeta((), ":4000".into(), "dxf_service".into())
        .unwrap();
    let mut id = 0;
    withImportJobSession(&jobs, |executor| {
        id = importer::CreateJob(
            executor,
            &ImportJobJsonCodec,
            "test",
            "t",
            8,
            "root@%",
            "",
            &importer::ImportParameters::default(),
            123,
        )?;
        Ok(())
    })
    .unwrap();
    let key = astersql_dxf_importinto::taskkey::ForJob(id);
    assert_eq!(
        tasks
            .GetTaskBaseByKeyWithHistory((), key.clone())
            .unwrap_err(),
        storage::ErrTaskNotFound
    );
    let context = astersql_dxf_framework_handle::Context::background();
    let (done, receive) = std::sync::mpsc::channel();
    let watchdog_context = context.clone();
    let watchdog = std::thread::spawn(move || {
        if receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
        {
            watchdog_context.cancel();
        }
    });
    let result = crate::import_into_storage::cancelImportJobWithFallbackHook(
        &context,
        id,
        &tasks,
        &jobs,
        || {
            tasks
                .CreateTask(
                    (),
                    key.clone(),
                    storage::proto::ImportInto,
                    "".into(),
                    1,
                    "".into(),
                    0,
                    Default::default(),
                    b"{}".to_vec(),
                )
                .unwrap();
        },
    );
    let _ = done.send(());
    watchdog.join().unwrap();
    result.expect("cancel must not wait for the task committed after the probe miss");
    assert_eq!(
        tasks
            .GetTaskBaseByKeyWithHistory((), key.clone())
            .unwrap()
            .State,
        storage::proto::TaskStatePending
    );
    assert_eq!(
        jobs.GetTaskBaseByKeyWithHistory((), key).unwrap_err(),
        storage::ErrTaskNotFound
    );
    withImportJobSession(&jobs, |executor| {
        let job = importer::GetJob(executor, &ImportJobJsonCodec, id, "", true)?;
        assert!(job.IsCancelled());
        assert_eq!(job.ErrorMessage, "cancelled by user");
        Ok(())
    })
    .unwrap();
}

use astersql_executor_importer::ImportSessionContext;
#[path = "importer/input_test_support.rs"]
mod input_support;

#[test]
#[allow(non_snake_case)]
fn TestNewImportPlanMatchesResolvedInput() {
    use crate::import_into::{ASTArgsFromImportPlan, NewImportPlan, ResolvedImportIntoPlan};
    use astersql_executor_importer as importer;
    use astersql_parser_ast as ast;
    use astersql_planner_core_operator_physicalop::MetadataTableAdapter;
    use astersql_table::Table;
    use std::sync::Arc;

    let session = input_support::TestSession("");
    let meta = Arc::new(astersql_meta_model::TableInfo {
        ID: 42,
        Name: ast::NewCIStr("t"),
        State: astersql_meta_model::StatePublic,
        ..Default::default()
    });
    let table = MetadataTableAdapter::New(&meta);
    for source in [importer::DataSourceTypeFile, importer::DataSourceTypeQuery] {
        let mut stmt = ast::ImportIntoStmt {
            Path: std::env::temp_dir()
                .join("data.csv")
                .to_string_lossy()
                .into_owned(),
            Format: Some("csv".into()),
            Options: vec![ast::LoadDataOpt {
                Name: "thread".into(),
                Value: Some(ast::ExprNode::IntValue(2)),
            }],
            ..Default::default()
        };
        let mut direct = importer::Input {
            DBName: "test".into(),
            DBID: 7,
            TableInfo: Some(meta.clone()),
            Path: stmt.Path.clone(),
            Format: stmt.Format.clone(),
            DataSourceType: source,
            UseNewCollate: table.UseNewCollate(),
            Options: vec![importer::ImportOption {
                Name: "thread".into(),
                Value: Some(importer::ImportOptionValue::Integer(2)),
            }],
            ..Default::default()
        };
        let from_sql = |stmt: &ast::ImportIntoStmt| {
            let resolved = ResolvedImportIntoPlan {
                DBName: "Test",
                DBID: 7,
                Statement: stmt,
                HasSelectPlan: source == importer::DataSourceTypeQuery,
            };
            let args = ASTArgsFromImportPlan(&resolved);
            assert_eq!(args.FileLocRef, ast::FileLocRef::ServerOrRemote);
            assert_eq!(args.OnDuplicate, ast::OnDuplicateKeyHandlingType::Replace);
            NewImportPlan(&session, &resolved, &table, 4)
        };
        let sql = from_sql(&stmt).unwrap();
        let input = importer::NewImportPlanFromInput(&session, Some(&direct), 4).unwrap();
        assert_eq!(sql.DataSourceType, source);
        assert!(!sql.SchemaReadOnlyBypass);
        assert_eq!(sql.Parameters, input.Parameters);
        assert_eq!(sql.ImportantSysVars, input.ImportantSysVars);
        assert_eq!(sql.SpecifiedOptionNames, input.SpecifiedOptionNames);
        let encode = |plan| {
            let bytes = astersql_dxf_importinto::taskinfo::TaskMeta {
                Plan: plan,
                ..Default::default()
            }
            .Marshal()
            .unwrap();
            // Object key order varies across independently constructed HashMaps.
            astersql_types::json_binary::ParseBinaryJSONFromString(
                std::str::from_utf8(&bytes).unwrap(),
            )
            .unwrap()
        };
        let mut sql = sql;
        sql.SchemaReadOnlyBypass = true; // submission authorization must not survive TaskMeta::Marshal
        assert_eq!(encode(sql), encode(input));
        stmt.Options[0].Value = Some(ast::ExprNode::StringValue(
            "bad".into(),
            "utf8mb4",
            "utf8mb4_bin",
        ));
        direct.Options[0].Value = Some(importer::ImportOptionValue::String("bad".into()));
        assert_eq!(
            from_sql(&stmt).err().unwrap(),
            importer::NewImportPlanFromInput(&session, Some(&direct), 4)
                .err()
                .unwrap()
        );
        stmt.Options[0].Value = Some(ast::ExprNode {
            Kind: ast::ExprKind::Column(Default::default()),
            ..Default::default()
        });
        assert!(from_sql(&stmt).err().unwrap().contains("thread"));
    }
}

fn plan_for_resolved_path(path: &str) -> String {
    use crate::import_into::{NewImportPlan, ResolvedImportIntoPlan};
    let stmt = astersql_parser_ast::ImportIntoStmt {
        Path: path.into(),
        ..Default::default()
    };
    let plan = ResolvedImportIntoPlan {
        DBName: "test",
        DBID: 7,
        Statement: &stmt,
        HasSelectPlan: false,
    };
    let table =
        astersql_planner_core_operator_physicalop::MetadataTableAdapter::New(&Default::default());
    NewImportPlan(&input_support::TestSession(""), &plan, &table, 4)
        .unwrap()
        .Path
}

#[test]
#[allow(non_snake_case)]
fn TestClassicS3ExternalID() {
    let path = "s3://bucket/file.csv?role-arn=role&external-id=allowed";
    assert_eq!(plan_for_resolved_path(path), path);
}

#[test]
#[allow(non_snake_case)]
fn TestNextGenS3ExternalID() {
    use astersql_objstore::{
        parse::{ParseBackend, StorageBackend},
        storage,
    };
    use astersql_planner_core::planbuilder::checkNextGenS3PathWithSem;
    use astersql_planner_core::planbuilder::{checkStarterS3Path, processNextGenS3PathWithSem};
    assert!(
        checkNextGenS3PathWithSem("tos://bucket?role-arn=arn")
            .unwrap_err()
            .0
            .contains("TOS with role ARN")
    );
    let starter = astersql_config_deploymode::IsStarter();
    let keyspace = astersql_config::get_global_keyspace_name();
    for scheme in ["s3", "ks3", "oss", "tos"] {
        let base = format!("{scheme}://bucket");
        if !starter {
            let foreign = if keyspace == "abc" { "other" } else { "abc" };
            let err =
                processNextGenS3PathWithSem(&format!("{base}?EXTERNAL-ID={foreign}")).unwrap_err();
            assert!(err.0.contains("explicit external ID"));
        }
        let err = checkNextGenS3PathWithSem(&base).unwrap_err();
        assert!(
            err.0
                .contains("without access key/secret access key or role ARN")
        );

        let auth = "access-key=ak&secret-access-key=sk";
        for prefix in ["", "EXTERNAL_ID=&", "external-id=allowed&EXTERNAL_ID=&"] {
            let err = checkStarterS3Path(&format!("{base}?{prefix}{auth}")).unwrap_err();
            assert!(
                err.0
                    .contains("external ID is required for Starter deployments")
            );
        }
        for (key, value) in [
            ("external-id", "allowed"),
            ("EXTERNAL_ID", "caller-provided"),
        ] {
            let path = format!("{base}?{key}={value}&{auth}");
            checkStarterS3Path(&path).unwrap();
            if starter {
                assert_eq!(processNextGenS3PathWithSem(&path).unwrap(), path);
                let err = checkNextGenS3PathWithSem(&format!("{base}?{key}={value}")).unwrap_err();
                assert!(
                    err.0
                        .contains("without access key/secret access key or role ARN")
                );
            }
            assert_eq!(plan_for_resolved_path(&path), path);
        }

        let mut path = format!("{base}?region=cn-beijing&{auth}");
        if starter {
            path.push_str("&external-id=allowed");
        }
        let resolved = processNextGenS3PathWithSem(&path).unwrap();
        let planned = plan_for_resolved_path(&resolved);
        assert_eq!(planned, resolved);
        assert!(planned.contains("external-id="));
        let backend = ParseBackend(&planned, None).unwrap();
        let StorageBackend::S3(s3) = &backend else {
            panic!("expected S3 backend for {scheme}");
        };
        assert_eq!(
            s3.external_id,
            if starter {
                "allowed"
            } else {
                keyspace.as_str()
            }
        );
        if scheme == "tos" {
            storage::New(&storage::Context::default(), &backend, None)
                .unwrap()
                .Close();
        }
    }
    for key in ["external-id", "external_id"] {
        let path = format!("s3://bucket/file.csv?role-arn=role&{key}=allowed");
        checkStarterS3Path(&path).unwrap();
        assert_eq!(plan_for_resolved_path(&path), path);
    }
    let path = "s3://bucket/file.csv?role-arn=role";
    assert!(checkStarterS3Path(path).is_err());
    assert_eq!(plan_for_resolved_path(path), path);
    if !astersql_config_deploymode::IsStarter() {
        let processed = processNextGenS3PathWithSem(path).unwrap();
        assert!(processed.contains("external-id="));
        assert_eq!(plan_for_resolved_path(&processed), processed);
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMaintenanceMode() {
    use crate::import_into::open_import;

    for nextgen in [false, true] {
        for maintenance in [false, true] {
            for restricted in [false, true] {
                let mut opened = false;
                let result = open_import::<String>(nextgen, maintenance, restricted, || {
                    opened = true;
                    Ok(())
                });
                if nextgen && maintenance && !restricted {
                    assert_eq!(
                        result.unwrap_err(),
                        "[executor:8277]During the maintenance window, IMPORT INTO is currently unavailable. It will be available after maintenance finishes"
                    );
                    assert!(!opened);
                } else {
                    result.unwrap();
                    assert!(opened);
                }
            }
        }
    }
    assert_eq!(
        open_import::<String>(true, true, true, || Err("child failed".into())),
        Err("child failed".into())
    );
}
