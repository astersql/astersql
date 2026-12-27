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

use astersql_config_kerneltype as kerneltype;
use astersql_domain_infosync as infosync;
use astersql_dxf_framework_handle as dxfhandle;
use astersql_dxf_framework_proto as dxfproto;
use astersql_dxf_framework_storage as storage;
use astersql_dxf_importinto::{ServerInfo, taskinfo::TaskMeta, taskkey};
use astersql_errors as errors;
use astersql_executor_importer as importer;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, Eq, PartialEq)]
/// 一次成功提交后返回的作业/任务标识。
pub struct SubmittedTask {
    /// SQL 导入作业 ID。
    pub JobID: i64,
    /// DXF 全局任务 ID。
    pub TaskID: i64,
    /// 稳定任务键（含类型与 job id，NextGen 可含 keyspace）。
    pub TaskKey: String,
}

/// IMPORT INTO 所需的事务边界：实现须在同一事务内创建 SQL job 与 DXF task
/// （或完成文档所述的 NextGen keyspace 交接）后再返回成功。
/// Transactional boundary required by IMPORT INTO: implementations create the
/// SQL job and DXF task in one transaction (or perform the documented
/// next-generation keyspace handoff) before returning success.
pub trait TaskSubmissionService: Send + Sync {
    /// 创建导入 job 与对应 DXF task，返回已提交标识。
    fn CreateJobAndTask(
        &self,
        task_meta: &TaskMeta,
        extra: dxfproto::ExtraParams,
        thread_count: i32,
        max_node_count: i32,
    ) -> Result<SubmittedTask, errors::SharedError>;
}

/// Classic 模式在创建 SQL job 的同一事务中切换表模式。
pub trait ClassicTableModeChanger: Send + Sync {
    fn AlterTableModeForImport(
        &self,
        session: &storage::sessionctx::Context,
        database_id: i64,
        table_id: i64,
    ) -> Result<(), errors::SharedError>;
}

/// 生产接线：DDL 操作由与 SQL job 事务相同的 session backend 执行。
pub struct StorageSessionTableModeChanger;

impl ClassicTableModeChanger for StorageSessionTableModeChanger {
    fn AlterTableModeForImport(
        &self,
        session: &storage::sessionctx::Context,
        database_id: i64,
        table_id: i64,
    ) -> Result<(), errors::SharedError> {
        session
            .AlterTableModeForImport(database_id, table_id)
            .map_err(|error| errors::New(error.to_string()))
    }
}

/// 使用 DXF storage 的事务和 SQL 会话执行完整提交顺序。
/// `running_on_user_keyspace` 由创建服务的真实存储运行时提供，避免从测试用
/// `storage::config` 的默认空 keyspace 推断用户/系统 KS。
pub struct StorageTaskSubmissionService {
    pub running_on_user_keyspace: bool,
    pub table_mode_changer: Arc<dyn ClassicTableModeChanger>,
    local_manager: storage::TaskManager,
    dxf_manager: Option<storage::TaskManager>,
    target_scope_override: Option<String>,
    classic_kernel_override: Option<bool>,
    after_user_job_created: Option<Arc<dyn Fn(i64) + Send + Sync>>,
}

impl StorageTaskSubmissionService {
    /// 从已初始化的本地/DXF 服务存储构造生产提交服务。
    pub fn NewWithStorageBackend(
        running_on_user_keyspace: bool,
    ) -> Result<Self, errors::SharedError> {
        Self::New(
            running_on_user_keyspace,
            Arc::new(StorageSessionTableModeChanger),
        )
    }

    pub fn New(
        running_on_user_keyspace: bool,
        table_mode_changer: Arc<dyn ClassicTableModeChanger>,
    ) -> Result<Self, errors::SharedError> {
        let local_manager =
            storage::GetTaskManager().map_err(|error| errors::New(error.to_string()))?;
        Ok(Self {
            running_on_user_keyspace,
            table_mode_changer,
            local_manager,
            dxf_manager: None,
            target_scope_override: None,
            classic_kernel_override: None,
            after_user_job_created: None,
        })
    }

    pub fn WithManagers(
        running_on_user_keyspace: bool,
        table_mode_changer: Arc<dyn ClassicTableModeChanger>,
        local_manager: storage::TaskManager,
        dxf_manager: storage::TaskManager,
        target_scope: String,
        classic_kernel: bool,
    ) -> Self {
        Self {
            running_on_user_keyspace,
            table_mode_changer,
            local_manager,
            dxf_manager: Some(dxf_manager),
            target_scope_override: Some(target_scope),
            classic_kernel_override: Some(classic_kernel),
            after_user_job_created: None,
        }
    }

    /// Scoped equivalent of Go's afterUserImportJobCreatedBeforeDXFTask hook.
    pub fn WithAfterUserJobCreated(mut self, hook: Arc<dyn Fn(i64) + Send + Sync>) -> Self {
        self.after_user_job_created = Some(hook);
        self
    }

    fn submit_dxf_task(
        manager: &storage::TaskManager,
        session: storage::sessionctx::Context,
        plan: &TaskMeta,
        job_id: i64,
        extra: &dxfproto::ExtraParams,
        thread_count: i32,
        max_node_count: i32,
        target_scope_override: Option<&str>,
    ) -> Result<i64, storage::Error> {
        let meta = plan
            .Marshal()
            .map_err(|error| storage::Error::new(error.to_string()))?;
        let target_scope = match target_scope_override {
            Some(scope) => scope.to_owned(),
            None => dxfhandle::GetTargetScope()
                .map_err(|error| storage::Error::new(error.to_string()))?,
        };
        manager.CreateTaskWithSession(
            (),
            session,
            taskkey::ForJob(job_id),
            storage::proto::ImportInto,
            plan.Plan.Keyspace.clone(),
            thread_count,
            target_scope,
            max_node_count,
            storage::proto::ExtraParams {
                ManualRecovery: extra.ManualRecovery,
                PauseOnKVDiskFull: extra.PauseOnKVDiskFull,
                MaxRuntimeSlots: extra.MaxRuntimeSlots,
                TargetSteps: extra.TargetSteps.clone(),
                PrepareMode: extra.PrepareMode,
            },
            meta,
        )
    }

    fn create_import_job(
        session: &storage::sessionctx::Context,
        plan: &importer::Plan,
    ) -> Result<i64, storage::Error> {
        let table = plan
            .TableInfo
            .as_ref()
            .ok_or_else(|| storage::Error::new("IMPORT INTO plan is missing table metadata"))?;
        let parameters = plan.Parameters.as_ref();
        let encoded_parameters = if let Some(parameters) = parameters {
            let mut fields = serde_json::Map::new();
            if !parameters.ColumnsAndVars.is_empty() {
                fields.insert(
                    "columns-and-vars".into(),
                    parameters.ColumnsAndVars.clone().into(),
                );
            }
            if !parameters.SetClause.is_empty() {
                fields.insert("set-clause".into(), parameters.SetClause.clone().into());
            }
            fields.insert(
                "file-location".into(),
                parameters.FileLocation.clone().into(),
            );
            fields.insert("format".into(), parameters.Format.clone().into());
            if !parameters.Options.is_empty() {
                fields.insert(
                    "options".into(),
                    serde_json::to_value(&parameters.Options)
                        .map_err(|error| storage::Error::new(error.to_string()))?,
                );
            }
            serde_json::to_vec(&fields)
        } else {
            serde_json::to_vec(&serde_json::Value::Null)
        }
        .map_err(|error| storage::Error::new(error.to_string()))?;
        storage::sqlexec::ExecSQL(
            (),
            session.GetSQLExecutor(),
            "INSERT INTO mysql.tidb_import_jobs\n            (table_schema, table_name, table_id, group_key, created_by, parameters, source_file_size, status, step)\n            VALUES (%?, %?, %?, %?, %?, %?, %?, %?, %?);",
            vec![
                plan.DBName.clone().into(),
                table.Name.L.clone().into(),
                table.ID.into(),
                plan.GroupKey.clone().into(),
                plan.User.clone().into(),
                encoded_parameters.into(),
                plan.TotalFileSize.into(),
                importer::jobStatusPending.into(),
                importer::jobStepNone.into(),
            ],
        )?;
        let rows = storage::sqlexec::ExecSQL(
            (),
            session.GetSQLExecutor(),
            "SELECT LAST_INSERT_ID();",
            vec![],
        )?;
        if rows.len() != 1 {
            return Err(storage::Error::new(format!(
                "unexpected result length: {}",
                rows.len()
            )));
        }
        Ok(rows[0].GetInt64(0))
    }
}

impl TaskSubmissionService for StorageTaskSubmissionService {
    fn CreateJobAndTask(
        &self,
        task_meta: &TaskMeta,
        extra: dxfproto::ExtraParams,
        thread_count: i32,
        max_node_count: i32,
    ) -> Result<SubmittedTask, errors::SharedError> {
        let local_manager = self.local_manager.clone();
        let mut job_id = 0;
        let mut task_id = 0;
        let mut submitted_plan = task_meta.clone();
        local_manager
            .WithNewTxn((), |session| {
                job_id = Self::create_import_job(&session, &submitted_plan.Plan)?;
                if self
                    .classic_kernel_override
                    .unwrap_or_else(kerneltype::IsClassic)
                {
                    self.table_mode_changer
                        .AlterTableModeForImport(
                            &session,
                            submitted_plan.Plan.DBID,
                            submitted_plan.Plan.TableInfo.as_ref().unwrap().ID,
                        )
                        .map_err(|error| storage::Error::new(error.to_string()))?;
                }
                if !self.running_on_user_keyspace {
                    submitted_plan.JobID = job_id;
                    task_id = Self::submit_dxf_task(
                        &local_manager,
                        session,
                        &submitted_plan,
                        job_id,
                        &extra,
                        thread_count,
                        max_node_count,
                        self.target_scope_override.as_deref(),
                    )?;
                }
                Ok(())
            })
            .map_err(|error| errors::New(error.to_string()))?;
        let dxf_manager = if self.running_on_user_keyspace {
            if let Some(hook) = &self.after_user_job_created {
                hook(job_id);
            }
            let manager = self
                .dxf_manager
                .clone()
                .map(Ok)
                .unwrap_or_else(storage::GetDXFSvcTaskMgr)
                .map_err(|error| errors::New(error.to_string()))?;
            manager
                .WithNewTxn((), |session| {
                    submitted_plan.JobID = job_id;
                    task_id = Self::submit_dxf_task(
                        &manager,
                        session,
                        &submitted_plan,
                        job_id,
                        &extra,
                        thread_count,
                        max_node_count,
                        self.target_scope_override.as_deref(),
                    )?;
                    Ok(())
                })
                .map_err(|error| errors::New(error.to_string()))?;
            manager
        } else {
            local_manager
        };
        dxfhandle::NotifyTaskChange();
        let task = dxf_manager
            .GetTaskBaseByID((), task_id)
            .map_err(|error| errors::New(error.to_string()))?;
        Ok(SubmittedTask {
            JobID: job_id,
            TaskID: task.ID,
            TaskKey: task.Key,
        })
    }
}

/// 提交单机/指定实例的 IMPORT INTO 任务（携带 eligible_instances 与 chunk_map）。
pub fn SubmitStandaloneImportTask(
    service: &dyn TaskSubmissionService,
    plan: &mut importer::Plan,
    statement: &str,
    chunk_map: HashMap<i32, Vec<importer::Chunk>>,
) -> Result<SubmittedTask, errors::SharedError> {
    let server = infosync::GetServerInfo().map_err(|error| errors::New(error.to_string()))?;
    let instance = ServerInfo {
        id: server.ID,
        ip: server.IP,
        listening_port: server.Port,
    };
    doSubmitImportTask(service, plan, statement, vec![instance], chunk_map)
}

/// 提交常规 IMPORT INTO 任务（无预分配实例与 chunk 映射）。
pub fn SubmitImportTask(
    service: &dyn TaskSubmissionService,
    plan: &mut importer::Plan,
    statement: &str,
) -> Result<SubmittedTask, errors::SharedError> {
    doSubmitImportTask(service, plan, statement, Vec::new(), HashMap::new())
}

/// 组装 TaskMeta 并调用提交服务；异步 prepare 时强制并发与节点数为 1。
fn doSubmitImportTask(
    service: &dyn TaskSubmissionService,
    plan: &mut importer::Plan,
    statement: &str,
    eligible_instances: Vec<ServerInfo>,
    chunk_map: HashMap<i32, Vec<importer::Chunk>>,
) -> Result<SubmittedTask, errors::SharedError> {
    // 缺少表元数据或非法 table ID 时直接失败。
    let table = plan
        .TableInfo
        .as_ref()
        .ok_or_else(|| errors::New("IMPORT INTO plan is missing table metadata"))?;
    if table.ID == 0 {
        return Err(errors::New("IMPORT INTO plan has an invalid table ID"));
    }
    let async_prepare = importer::ShouldUseAsyncPrepare(Some(plan));
    let task_meta = TaskMeta {
        Plan: plan.clone(),
        Stmt: statement.to_owned(),
        EligibleInstances: eligible_instances,
        ChunkMap: chunk_map,
        ..Default::default()
    };
    let extra = dxfproto::ExtraParams {
        ManualRecovery: plan.ManualRecovery,
        PrepareMode: if async_prepare {
            dxfproto::PrepareModeRequired
        } else {
            dxfproto::PrepareModeDisabled
        },
        ..Default::default()
    };
    let thread_count = if async_prepare {
        plan.ThreadCnt = 1;
        plan.MaxNodeCnt = 1;
        1
    } else {
        i32::try_from(plan.ThreadCnt)
            .map_err(|_| errors::New("IMPORT INTO thread count exceeds i32"))?
    };
    let max_node_count = if async_prepare { 1 } else { plan.MaxNodeCnt };

    service.CreateJobAndTask(&task_meta, extra, thread_count, max_node_count)
}

/// 共享的任务提交服务句柄。
pub type SharedTaskSubmissionService = Arc<dyn TaskSubmissionService>;
