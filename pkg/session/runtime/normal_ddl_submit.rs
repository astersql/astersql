// Copyright 2026 AsterSQL.
//! Ordinary DDL submission and durable history waiting on the shared system pool.
use super::system_session::SystemSessionPool;
use astersql_ddl_jobsubmit as submit;
use astersql_meta_model::group_3::{Job, JobState};
use std::sync::Arc;

struct Bdr;
impl submit::BdrPolicy for Bdr {
    fn is_denied(&self, role: &str, tp: submit::JobType, _: &submit::JobArgs) -> bool {
        use astersql_ddl_bdr::ast::BDRRole;
        let role = match role {
            "primary" => BDRRole::Primary,
            "secondary" => BDRRole::Secondary,
            "none" | "" => BDRRole::None,
            _ => BDRRole::Unknown,
        };
        astersql_ddl_bdr::IsDenied(role, tp.code() as u8, None)
    }
}
pub(super) fn submit_and_wait(
    pool: &Arc<SystemSessionPool>,
    cancel: &astersql_owner::manager::Context,
    state: Option<Arc<dyn submit::ServerState>>,
    job: &mut Job,
) -> Result<(), String> {
    if matches!(
        job.tp,
        astersql_meta_model::group_3::ACTION_CREATE_MATERIALIZED_VIEW
            | astersql_meta_model::group_3::ACTION_CREATE_MATERIALIZED_VIEW_LOG
    ) && job.table_id == 0
    {
        use submit::SessionPool;
        let mut args: serde_json::Value =
            serde_json::from_slice(&job.raw_args).map_err(|e| e.to_string())?;
        let mut allocator = SessionPool::get(pool.as_ref()).map_err(|e| e.to_string())?;
        let result = (|| -> Result<i64, submit::Error> {
            allocator.begin()?;
            submit::lock_global_id_key(allocator.as_mut())?;
            let id = allocator.generate_global_ids(1)?[0];
            allocator.commit()?;
            Ok(id)
        })();
        if result.is_err() {
            allocator.rollback();
        }
        SessionPool::put(pool.as_ref(), allocator);
        job.table_id = result.map_err(|e| e.to_string())?;
        args["table_info"]["id"] = job.table_id.into();
        job.raw_args = serde_json::to_vec(&args).map_err(|e| e.to_string())?;
    }
    let manager = astersql_ddl_systable::new_manager(pool.clone());
    let min = Arc::new(astersql_ddl_systable::new_min_job_id_refresher(
        manager.clone(),
    ));
    min.refresh(&astersql_ddl_systable::Context::default());
    let mut options = pool.table_mode_submit_options(manager, min, state);
    options.bdr_policy = Arc::new(Bdr);
    let vars = pool.acquire()?.ddl_session_variables()?;
    let mut spec = submit::JobSpec {
        job: submit::Job {
            version: 2,
            schema_id: job.schema_id,
            table_id: job.table_id,
            schema_name: job.schema_name.clone(),
            table_name: job.table_name.clone(),
            job_type: match job.tp {
                12 => submit::JobType::ModifyColumn,
                14 => submit::JobType::RenameTable,
                47 => submit::JobType::RenameTables,
                tp => submit::JobType::Other(tp as i64),
            },
            query: job.query.clone(),
            cdc_write_source: job.cdc_write_source,
            sql_mode: job.sql_mode,
            session_vars: job.session_vars.clone(),
            check_schema_read_only: job.check_schema_read_only,
            reorg_meta: job.reorg_meta.as_ref().map(|meta| {
                serde_json::from_value(
                    serde_json::to_value(meta).expect("reorg metadata serialization"),
                )
                .map(Arc::new)
                .expect("reorg metadata snapshot")
            }),
            binlog_info_present: true,
            need_reorg: job.may_need_reorg(),
            involving_schemas: job
                .involving_schema_info
                .iter()
                .map(|info| (info.database.clone(), info.table.clone()))
                .collect(),
            ..Default::default()
        },
        args: submit::JobArgs::Opaque(job.raw_args.clone()),
        id_allocated: true,
    };
    if spec.job.cdc_write_source == 0 {
        spec.job.cdc_write_source = vars.cdc_write_source;
    }
    if job.tp == astersql_meta_model::group_3::ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER {
        let args: astersql_meta_model::group_2::RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs =
            serde_json::from_slice(&job.raw_args).map_err(|e| e.to_string())?;
        spec.id_allocated = args.NewMLogID != 0;
        spec.args = submit::JobArgs::MViewCutover(args);
    }
    if job.tp == 11 {
        let original: serde_json::Value =
            serde_json::from_slice(&job.raw_args).map_err(|e| e.to_string())?;
        let old_ids = original
            .get("old_partition_ids")
            .and_then(|v| v.as_array())
            .map(|ids| ids.iter().filter_map(|id| id.as_i64()).collect())
            .unwrap_or_default();
        spec.job.job_type = submit::JobType::TruncateTable;
        spec.id_allocated = false;
        spec.args = submit::JobArgs::TruncateTable {
            old_partition_ids: old_ids,
            new_table_id: 0,
            new_partition_ids: Vec::new(),
        };
        options.before_insert_with_assigned_ids = Some(Arc::new(move |specs| {
            for spec in specs {
                if let submit::JobArgs::TruncateTable {
                    new_table_id,
                    new_partition_ids,
                    ..
                } = &spec.args
                {
                    let mut value = original.clone();
                    value["new_table_id"] = (*new_table_id).into();
                    value["new_partition_ids"] = serde_json::json!(new_partition_ids);
                    spec.args = submit::JobArgs::Opaque(
                        serde_json::to_vec(&value).expect("Go job args JSON"),
                    );
                }
            }
            None
        }));
    }
    submit::submit_batch(&options, std::slice::from_mut(&mut spec)).map_err(|e| e.to_string())?;
    job.id = spec.job.id;
    loop {
        if cancel.is_cancelled() {
            return Err(format!("DDL waiting cancelled for job {}", job.id));
        }
        if let Some(history) = pool.acquire()?.persistent_history(job.id)? {
            *job = history;
            if job.state == JobState::Synced {
                return Ok(());
            }
            return Err(job
                .error
                .clone()
                .unwrap_or_else(|| format!("DDL job {} ended in {:?}", job.id, job.state)));
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}
impl super::ConcreteSession {
    pub(super) fn persistent_actions_enabled(&self) -> bool {
        self.domain
            .ddl()
            .is_some_and(|service| service.supports_persistent_actions())
    }
    pub(super) fn submit_normal_action(
        &self,
        database: &str,
        table: &str,
        action: u8,
        args: serde_json::Value,
    ) -> super::SessionResult<()> {
        use astersql_meta_model::group_3::*;
        let kind = match action {
            ACTION_DROP_MATERIALIZED_VIEW => "drop materialized view",
            ACTION_DROP_MATERIALIZED_VIEW_LOG => "drop materialized view log",
            ACTION_DROP_MATERIALIZED_VIEW_SHADOW => "drop materialized view shadow table",
            _ => return self.submit_runtime_action(0, database, table, action, args),
        };
        let id = super::begin_runtime_ddl_job(&self.domain, database, table, kind);
        let guard = super::RuntimeDdlJobGuard::new(id);
        if let Some(info) = self.snapshot_table(&self.domain.info_schema(), database, table) {
            super::attach_runtime_ddl_snapshot(id, vec![(database.to_owned(), (*info).clone())]);
        }
        let result = self.submit_runtime_action(id, database, table, action, args);
        guard.finish(&result);
        result
    }

    pub(super) fn submit_runtime_action(
        &self,
        runtime_id: i64,
        database: &str,
        table: &str,
        action: u8,
        args: serde_json::Value,
    ) -> super::SessionResult<()> {
        let info = self
            .snapshot_table(&self.domain.info_schema(), database, table)
            .ok_or_else(|| super::SessionError::new(format!("unknown table {database}.{table}")))?;
        let db = self
            .domain
            .info_schema()
            .AllSchemas()
            .into_iter()
            .find(|db| db.name.lower == database.to_ascii_lowercase())
            .ok_or_else(|| super::SessionError::new(format!("unknown database {database}")))?;
        let mode = astersql_parser_mysql::r#const::GetSQLMode(&self.state.borrow().sql_mode)
            .map_err(|e| super::SessionError::new(e.to_string()))?;
        let mut args = args;
        let query = if matches!(action, 81..=83) {
            args.as_object_mut()
                .and_then(|map| map.remove("statement_sql"))
                .and_then(|sql| sql.as_str().map(str::to_owned))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut job = Job {
            query,
            tp: action,
            check_schema_read_only: !self.can_bypass_restricted_read_only(false),
            schema_id: db.id,
            table_id: info.ID,
            schema_name: database.to_ascii_lowercase(),
            table_name: table.to_ascii_lowercase(),
            sql_mode: mode.0 as u64,
            raw_args: serde_json::to_vec(&args)
                .map_err(|e| super::SessionError::new(e.to_string()))?,
            ..Default::default()
        };
        if action == astersql_meta_model::group_3::ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER {
            let schema = self.domain.info_schema();
            let shadow = args["shadow_table_id"]
                .as_i64()
                .ok_or_else(|| super::SessionError::new("missing shadow table id"))?;
            let databases = schema.AllSchemas();
            job.involving_schema_info = cutover_involving_tables(info.ID, shadow, |id| {
                let table = schema.TableByID(id).ok_or_else(|| {
                    format!("refresh materialized view complete OUT OF PLACE cutover: table {id} not found")
                })?.ModelMeta().map_err(|e| e.to_string())?;
                let db = databases.iter().find(|db| db.id == table.DBID)
                    .ok_or_else(|| format!("database {} not found", table.DBID))?;
                Ok((db.name.lower.clone(), (*table).clone()))
            }).map_err(super::SessionError::new)?;
        }
        if matches!(action, 81..=83) {
            job.schema_id = args["policy_id"].as_i64().unwrap_or_default();
            job.involving_schema_info = vec![astersql_meta_model::group_3::InvolvingSchemaInfo {
                database: job.schema_name.clone(),
                table: job.table_name.clone(),
                ..Default::default()
            }];
        }
        if action == 12 {
            let new: astersql_meta_model::ColumnInfo =
                serde_json::from_value(args["column"].clone())
                    .map_err(|e| super::SessionError::new(e.to_string()))?;
            let old_name: astersql_parser_ast::CIStr =
                serde_json::from_value(args["old_column_name"].clone())
                    .map_err(|e| super::SessionError::new(e.to_string()))?;
            let old = info
                .Columns
                .iter()
                .find(|c| c.Name.L == old_name.L)
                .ok_or_else(|| {
                    super::SessionError::new(format!("unknown column {}", old_name.O))
                })?;
            let stored = args.get("modify_column_type")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| super::SessionError::new(e.to_string()))?
                .unwrap_or_default();
            astersql_ddl::persistent_modify_column::prepare_modify_job(
                &mut job, &info, old, &new, stored,
            )
            .map_err(super::SessionError::new)?;
            if runtime_id != 0 {
                // Load all dependencies at one committed version. The source
                // InfoSchema snapshot may predate the last view publication.
                let snapshot = self
                    .domain
                    .storage_handle()
                    .with_storage(|store| {
                        let v = store.CurrentVersion("global")?;
                        Ok::<_, astersql_kv::Error>(store.GetSnapshot(v))
                    })
                    .map_err(|e| super::SessionError::new(e.to_string()))?;
                let reader = astersql_meta::SnapshotReader::new(snapshot);
                let lookup = |id: i64| {
                    reader
                        .get_table(db.id, id)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("missing table {id}"))
                };
                let current = lookup(info.ID).map_err(super::SessionError::new)?;
                let mut columns = vec![new];
                if let Some(batch) = args["mview_batch"].as_array() {
                    for value in batch {
                        columns.push(
                            serde_json::from_value(value.clone())
                                .map_err(|e| super::SessionError::new(e.to_string()))?,
                        );
                    }
                }
                for (index, column) in columns.iter().enumerate() {
                    let prior = if index == 0 {
                        old
                    } else {
                        current
                            .Columns
                            .iter()
                            .find(|c| c.Name.L == column.Name.L)
                            .ok_or_else(|| super::SessionError::new("unknown batch column"))?
                    };
                    astersql_ddl::persistent_modify_column::related_column_updates(
                        &current, prior, column, lookup,
                    )
                    .map_err(super::SessionError::new)?;
                }
                let mut pending = vec![current];
                let mut seen = std::collections::BTreeSet::new();
                let mut names = Vec::new();
                while let Some(table) = pending.pop() {
                    if !seen.insert(table.ID) {
                        continue;
                    }
                    names.push(table.Name.L);
                    if let Some(links) = table.MaterializedViewBase {
                        for id in std::iter::once(links.MLogID)
                            .chain(links.MViewIDs)
                            .filter(|id| *id != 0)
                        {
                            pending.push(lookup(id).map_err(super::SessionError::new)?);
                        }
                    }
                }
                if names.len() > 1 {
                    job.involving_schema_info = names
                        .into_iter()
                        .map(|table| astersql_meta_model::group_3::InvolvingSchemaInfo {
                            database: job.schema_name.clone(),
                            table,
                            ..Default::default()
                        })
                        .collect();
                }
            }
        }
        if action == 7 {
            job.need_reorg = true;
        }
        if action == 12 || action == 7 {
            for name in [
                astersql_sessionctx_vardef::TiDBAnalyzeVersion,
                astersql_sessionctx_vardef::TiDBEnableDDLAnalyze,
            ] {
                if let Some(value) = self.session_vars.GetSystemVar(name) {
                    job.session_vars.insert(name.to_owned(), value);
                }
            }
            use astersql_meta_model::group_3::{CurrentReorgMetaVersion, DDLReorgMeta};
            let (name, offset) = match *self.time_zone.borrow() {
                super::session::RuntimeTimeZone::Named(zone) => (zone.name().to_owned(), 0),
                super::session::RuntimeTimeZone::Fixed(zone) => {
                    (String::new(), zone.local_minus_utc())
                }
            };
            let mut meta = DDLReorgMeta {
                SQLMode: job.sql_mode,
                Location: Some(Box::new(astersql_meta_model::TimeZoneLocation {
                    name,
                    offset,
                    ..Default::default()
                })),
                ResourceGroupName: self.statement_resource_group(),
                Version: CurrentReorgMetaVersion,
                UseNewCollate: Some(astersql_util_collate::NewCollationEnabled()),
                ..Default::default()
            };
            if let Some(value) = self
                .session_vars
                .GetSystemVar(astersql_sessionctx_vardef::TiDBDDLReorgWorkerCount)
            {
                meta.SetConcurrency(value.parse().unwrap_or(0));
            }
            if let Some(value) = self
                .session_vars
                .GetSystemVar(astersql_sessionctx_vardef::TiDBDDLReorgBatchSize)
            {
                meta.SetBatchSize(value.parse().unwrap_or(0));
            }
            meta.SetMaxWriteSpeed(astersql_sessionctx_vardef::DDLReorgMaxWriteSpeed.Load());
            if job.need_reorg {
                meta.IsFastReorg = self
                    .domain
                    .global_system_variable(astersql_sessionctx_vardef::TiDBDDLEnableFastReorg)
                    .map(|value| astersql_sessionctx_variable::TiDBOptOn(&value))
                    .unwrap_or_else(|| astersql_sessionctx_vardef::EnableFastReorg.Load());
                meta.IsDistReorg = astersql_sessionctx_vardef::EnableDistTask.Load();
                meta.TargetScope = if astersql_config_kerneltype::IsNextGen() {
                    "dxf_service".to_owned()
                } else {
                    astersql_config::get_global_config()
                        .instance
                        .tidb_service_scope
                        .clone()
                };
                if let Some(value) = self
                    .session_vars
                    .GetSystemVar(astersql_sessionctx_vardef::TiDBMaxDistTaskNodes)
                {
                    meta.MaxNodeCount = value.parse().unwrap_or(0);
                }
                if matches!(
                    job.schema_name.as_str(),
                    "mysql"
                        | "sys"
                        | "information_schema"
                        | "performance_schema"
                        | "metrics_schema"
                ) {
                    meta.IsFastReorg = false;
                    meta.IsDistReorg = false;
                }
                if action == 7 && meta.IsDistReorg && !meta.IsFastReorg {
                    return Err(super::SessionError::new(
                        "[ddl:8200]Unsupported distributed task without fast reorganization",
                    ));
                }
            }
            job.reorg_meta = Some(meta);
        }

        if action == 14 {
            job.schema_id = args
                .get("new_schema_id")
                .and_then(|id| id.as_i64())
                .unwrap_or(job.schema_id);
        }
        self.domain
            .ddl()
            .ok_or_else(|| super::SessionError::new("normal DDL service unavailable"))?
            .submit_persistent_job(&mut job)
            .map_err(super::SessionError::new)?;
        if runtime_id != 0
            && let Some(running) = super::RUNTIME_DDL_JOBS
                .lock()
                .expect("runtime DDL jobs lock poisoned")
                .active
                .get_mut(&runtime_id)
        {
            // ADMIN history must identify the synced job in DDLJobHistory.
            running.id = job.id;
        }
        if (action == 12 && !job.involving_schema_info.is_empty())
            || matches!(
                action,
                astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW
                    | astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW_LOG
            )
        {
            self.domain
                .refresh_materialized_view_metadata()
                .map_err(|e| super::SessionError::new(e.to_string()))?;
        } else {
            self.domain
                .reload()
                .map_err(|e| super::SessionError::new(e.to_string()))?;
        }
        self.update_self_version_with_retry()
    }
}

pub(super) fn cutover_involving_tables(
    old: i64,
    shadow: i64,
    lookup: impl Fn(i64) -> Result<(String, astersql_meta_model::TableInfo), String>,
) -> Result<Vec<astersql_meta_model::group_3::InvolvingSchemaInfo>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    let mut add = |id, (database, table): (String, astersql_meta_model::TableInfo)| {
        if seen.insert(id) {
            result.push(astersql_meta_model::group_3::InvolvingSchemaInfo {
                database,
                table: table.Name.L.clone(),
                ..Default::default()
            });
        }
        table
    };
    let view = add(old, lookup(old)?);
    let mut inputs = Vec::new();
    for &id in &view
        .MaterializedView
        .as_ref()
        .ok_or("old materialized view metadata missing")?
        .BaseTableIDs
    {
        let base = add(id, lookup(id)?);
        if let Some(log) = base.MaterializedViewBase.filter(|b| b.MLogID != 0) {
            inputs.push(log.MLogID);
        }
    }
    add(shadow, lookup(shadow)?);
    for id in inputs {
        let log = lookup(id)?;
        if log
            .1
            .MaterializedViewLog
            .as_ref()
            .is_some_and(|l| l.DependentMViewIDs.contains(&old))
        {
            add(id, log);
        }
    }
    if let Some(base) = view.MaterializedViewBase {
        if base.MLogID != 0 {
            add(base.MLogID, lookup(base.MLogID)?);
        }
        for id in base.MViewIDs {
            add(id, lookup(id)?);
        }
    }
    Ok(result)
}
