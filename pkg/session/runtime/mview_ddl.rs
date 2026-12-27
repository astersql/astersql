// Copyright 2026 AsterSQL.

use super::*;

// Resolve CURRENT_DATE against this evaluation's clock and timezone.
// Only the typed value is transient; metadata keeps the original expression.
pub(super) fn build_schedule_expression(
    context: &dyn astersql_expression::BuildContext,
    expression: &ast::ExprNode,
) -> Result<astersql_expression::ExprBox, astersql_expression::errors::Error> {
    // The DDL worker reparses stored expressions as SELECT (<expression>).
    let mut expression = expression;
    while let ast::ExprKind::Parentheses(inner) = &expression.Kind {
        expression = inner;
    }
    if let ast::ExprKind::Function { FnName, Args, .. } = &expression.Kind
        && FnName.L == "current_date"
        && Args.is_empty()
    {
        let tp = astersql_parser_mysql::r#type::TypeDate;
        let date = astersql_expression::GetTimeValue(context, "current_date", tp, 0, None)?;
        return Ok(Box::new(astersql_expression::Constant::with_type(
            date,
            *astersql_expression::types::NewFieldType(tp),
        )));
    }
    astersql_planner_core::PlannerBuildSimpleExpr(context, expression, Vec::new())
}

pub(super) fn mlog_schedule_unix_seconds(
    session: &ConcreteSession,
    expression: &ast::ExprNode,
) -> SessionResult<Option<i64>> {
    let context = plan_context_with_params(
        Arc::clone(&session.session_vars),
        &[],
        false,
        session.sql_dialect(),
    );
    let expression_context = astersql_planner_core_base::PlanContext::GetExprCtx(context.as_ref());
    let built = build_schedule_expression(expression_context, expression)
        .map_err(|error| session_error("build MLog purge schedule", error))?;
    let (value, null) = built
        .EvalTime(
            expression_context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|error| session_error("evaluate MLog purge schedule", error))?;
    let value = (!null).then(|| value.String());
    value
        .map(|value| {
            let local = parse_runtime_datetime(&value).ok_or_else(|| {
                SessionError::new(format!("invalid MLog purge schedule time {value:?}"))
            })?;
            Ok(local.and_utc().timestamp())
        })
        .transpose()
}

pub(super) fn schedule_eval_context(
    mode: astersql_parser_mysql::r#const::SQLMode,
) -> Arc<astersql_expression_exprstatic::EvalContext> {
    use astersql_expression_exprstatic::{
        NewEvalContext, WithErrLevelMap, WithLocation, WithSQLMode, WithTypeFlags, errctx,
    };
    let flags = astersql_types::scalar::StrictFlags
        .WithTruncateAsWarning(!mode.HasStrictMode())
        .WithIgnoreInvalidDateErr(mode.HasAllowInvalidDatesMode())
        .WithIgnoreZeroInDate(!mode.HasStrictMode() || mode.HasAllowInvalidDatesMode())
        .WithCastTimeToYearThroughConcat(true);
    let mut levels = [errctx::Level::LevelError; errctx::errGroupCount];
    for group in [
        errctx::ErrGroup::ErrGroupTruncate,
        errctx::ErrGroup::ErrGroupBadNull,
        errctx::ErrGroup::ErrGroupNoDefault,
    ] {
        levels[group as usize] = errctx::ResolveErrLevel(false, !mode.HasStrictMode());
    }
    levels[errctx::ErrGroup::ErrGroupDividedByZero as usize] =
        errctx::ResolveErrLevel(!mode.HasErrorForDivisionByZeroMode(), !mode.HasStrictMode());
    std::sync::Arc::new(NewEvalContext(vec![
        WithSQLMode(mode),
        WithLocation(chrono_tz::UTC),
        WithTypeFlags(flags),
        WithErrLevelMap(levels),
    ]))
}

// Preserve MySQL DATE values (including ALLOW_INVALID_DATES) until the caller
// actually needs to convert the schedule to an instant.
pub(super) fn evaluate_materialized_schedule(
    expression: &ast::ExprNode,
    sql_mode: astersql_parser_mysql::r#const::SQLMode,
) -> SessionResult<Option<astersql_types::time::Time>> {
    let eval = schedule_eval_context(sql_mode);
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::clone(&eval)),
    ]);
    let built = build_schedule_expression(&context, expression)
        .map_err(|error| session_error("build MLog purge NEXT", error))?;
    let value = built
        .Eval(eval.as_ref(), astersql_expression::chunk::Row::default())
        .map_err(|error| session_error("evaluate materialized schedule", error))?;
    if value.IsNull() {
        return Ok(None);
    }
    if value.Kind() != astersql_types::datum::KindMysqlTime
        || !matches!(
            value.GetMysqlTime().Type(),
            astersql_parser_mysql::r#type::TypeDate
                | astersql_parser_mysql::r#type::TypeDatetime
                | astersql_parser_mysql::r#type::TypeTimestamp
        )
    {
        return Err(SessionError::new(
            "materialized schedule expression expected DATE/DATETIME/TIMESTAMP",
        ));
    }
    Ok(Some(value.GetMysqlTime()))
}

pub(super) fn mlog_schedule_unix_seconds_with_mode(
    expression: &ast::ExprNode,
    sql_mode: astersql_parser_mysql::r#const::SQLMode,
) -> SessionResult<Option<i64>> {
    let Some(value) = evaluate_materialized_schedule(expression, sql_mode)? else {
        return Ok(None);
    };
    let value = value.String();
    let datetime = parse_runtime_datetime(&value)
        .ok_or_else(|| SessionError::new(format!("invalid MLog purge NEXT time {value:?}")))?;
    Ok(Some(datetime.and_utc().timestamp()))
}

impl ConcreteSession {
    fn mlog_purge_metadata(
        &self,
        purge: Option<&ast::MLogPurgeClause>,
        creating: bool,
    ) -> SessionResult<(String, String, String)> {
        let Some(purge) = purge else {
            return Ok(Default::default());
        };

        if purge.Immediate {
            return Err(SessionError::new(if creating {
                "PURGE IMMEDIATE is not supported for CREATE MATERIALIZED VIEW LOG"
            } else {
                "PURGE IMMEDIATE is not supported for ALTER MATERIALIZED VIEW LOG"
            }));
        }
        if creating && purge.Next.is_none() {
            return Err(SessionError::new(
                "PURGE NEXT is required for CREATE MATERIALIZED VIEW LOG",
            ));
        }
        let (start, next) =
            self.schedule_metadata(purge.StartWith.as_ref(), purge.Next.as_ref(), "PURGE")?;
        Ok(("DEFERRED".to_owned(), start, next))
    }

    pub(super) fn schedule_metadata(
        &self,
        start: Option<&ast::ExprNode>,
        next: Option<&ast::ExprNode>,
        kind: &str,
    ) -> SessionResult<(String, String)> {
        let context = plan_context_with_params(
            Arc::clone(&self.session_vars),
            &[],
            false,
            self.sql_dialect(),
        );
        let expression_context =
            astersql_planner_core_base::PlanContext::GetExprCtx(context.as_ref());
        let validate = |expression: &ast::ExprNode, clause: &str| -> SessionResult<String> {
            let built = build_schedule_expression(expression_context, expression)
                .map_err(|error| session_error("build materialized schedule", error))?;
            let tp = built.GetType(expression_context.GetEvalCtx()).GetType();
            if !matches!(
                tp,
                astersql_parser_mysql::r#type::TypeDate
                    | astersql_parser_mysql::r#type::TypeDatetime
                    | astersql_parser_mysql::r#type::TypeTimestamp
            ) {
                return Err(SessionError::new(format!(
                    "{clause} expression must return DATE/DATETIME/TIMESTAMP"
                )));
            }
            ast::sql_restore::restore_expr(expression)
                .map_err(|error| SessionError::new(format!("restore {clause}: {error}")))
        };
        Ok((
            start
                .map(|e| validate(e, &format!("{kind} START WITH")))
                .transpose()?
                .unwrap_or_default(),
            next.map(|e| validate(e, &format!("{kind} NEXT")))
                .transpose()?
                .unwrap_or_default(),
        ))
    }

    pub(super) fn execute_add_mlog_columns(
        &self,
        statement: &ast::AlterMaterializedViewLogStmt,
    ) -> SessionResult<()> {
        use astersql_meta_model::{ColumnInfo, DefaultValue};
        use astersql_parser_mysql::r#type as mysql;
        let [action] = statement.Actions.as_slice() else {
            return Err(SessionError::new(
                "[ddl:8200]Unsupported ALTER MATERIALIZED VIEW LOG with multiple ADD COLUMN actions",
            ));
        };
        let target = statement
            .Table
            .as_ref()
            .ok_or_else(|| SessionError::new("missing materialized view log target"))?;
        let db = if target.Schema.L.is_empty() {
            self.current_database()
        } else {
            target.Schema.L.clone()
        };
        let base = self
            .domain
            .table_by_name(&db, &target.Name.L)
            .map_err(|e| session_error("resolve base table", e))?;
        let name = astersql_meta_model::MaterializedViewLogTableName(&base.Name);
        self.check_materialized_alter_privilege(&db, &name)?;
        let log = self
            .domain
            .table_by_name(&db, &name.L)
            .map_err(|e| session_error("resolve materialized view log", e))?;
        astersql_table::mview_log::validate_meta(&base, &log)
            .map_err(|e| SessionError::new(e.to_string()))?;
        let mut seen: HashSet<_> = log.Columns.iter().map(|c| c.Name.L.clone()).collect();
        let mut columns = Vec::new();
        for requested in &action.Cols {
            if !seen.insert(requested.L.clone()) {
                return Err(SessionError::new(format!(
                    "[ddl:1060]Duplicate column name '{}'",
                    requested.O
                )));
            }
            let src = base
                .Columns
                .iter()
                .find(|c| c.Name.L == requested.L && !c.Hidden)
                .ok_or_else(|| {
                    SessionError::new(format!(
                        "[ddl:1054]Unknown column '{}' in 'field list'",
                        requested.O
                    ))
                })?;
            let tp = src.GetType();
            let binary = src.FieldType.GetCharset() == astersql_parser_charset::CharsetBin;
            let blob = astersql_parser_types::IsTypeBlob(tp);
            if tp == mysql::TypeJSON || blob && binary {
                let kind = if tp == mysql::TypeJSON {
                    "JSON"
                } else {
                    "BLOB"
                };
                return Err(SessionError::new(format!(
                    "ALTER MATERIALIZED VIEW LOG does not support {kind} column {}",
                    requested.O
                )));
            }
            // A generated base column is logged as its computed value, never
            // as an expression evaluated against a partial log row.
            let mut col = ColumnInfo {
                Name: src.Name.clone(),
                FieldType: src.FieldType.clone(),
                ..Default::default()
            };
            col.FieldType.DelFlag(
                mysql::PriKeyFlag
                    | mysql::UniqueKeyFlag
                    | mysql::MultipleKeyFlag
                    | mysql::AutoIncrementFlag
                    | mysql::OnUpdateNowFlag,
            );
            if mysql::HasNotNullFlag(col.GetFlag())
                && !binary
                && (blob
                    || matches!(
                        tp,
                        mysql::TypeString | mysql::TypeVarchar | mysql::TypeVarString
                    ))
            {
                col.SetOriginDefaultValue(Some(DefaultValue::String(b" ".to_vec())))
                    .map_err(|e| session_error("set MLog origin default", e))?;
            } else {
                astersql_ddl::persistent_drop_column::origin_default(&mut col)
                    .map_err(SessionError::new)?;
            }
            columns.push(col);
        }
        if columns.is_empty() {
            return Err(SessionError::new("ADD COLUMN requires columns"));
        }
        let kind = if columns.len() == 1 {
            "add column"
        } else {
            "multi schema change"
        };
        let id = begin_runtime_ddl_job(&self.domain, &db, &name.L, kind);
        let guard = RuntimeDdlJobGuard::new(id);
        let cancelled = |staged: &[ColumnInfo]| {
            let subjobs = staged
                .iter()
                .map(|col| (&col.Name.L, col.State))
                .collect::<Vec<_>>();
            let checkpoint = serde_json::json!({
                "id":id, "type":kind, "schema":db, "table":name.L, "subjobs":subjobs
            });
            astersql_testkit_testfailpoint::inject_value(
                "github.com/pingcap/tidb/pkg/ddl/afterWaitSchemaSynced",
                &checkpoint.to_string(),
            );
            runtime_ddl_cancelled(id)
        };
        // Keep the worker lock until publication (or rollback) and job cleanup.
        let mut lock = None;
        let result = (|| {
            if base.MaterializedView.is_some() {
                let owner = system_session::RefreshLock::worker_id();
                let mut pending = (*log).clone();
                lock = Some(self.lock_mlog_add(owner, id, &db, &base, &pending)?);
                // The runtime commits the batch atomically. Keep intermediate
                // columns on the scheduling claim, outside the KV transaction,
                // so a pause can release the worker without blocking refresh.
                for column in &columns {
                    pending.Columns.push(column.clone());
                    for state in [
                        astersql_meta_model::StateDeleteOnly,
                        astersql_meta_model::StateWriteOnly,
                        astersql_meta_model::StateWriteReorganization,
                    ] {
                        pending.Columns.last_mut().unwrap().State = state;
                        attach_runtime_ddl_table_info(id, pending.clone());
                        let checkpoint = serde_json::json!({
                            "id": id, "table": name.L, "type": kind,
                            "subjobs": pending.Columns[log.Columns.len()..].iter()
                                .map(|c| (&c.Name.L,c.State)).collect::<Vec<_>>()
                        });
                        astersql_testkit_testfailpoint::inject_value(
                            "github.com/pingcap/tidb/pkg/ddl/afterMLogColumnState",
                            &checkpoint.to_string(),
                        );
                        let mut jobs = RUNTIME_DDL_JOBS.lock().unwrap();
                        while jobs.active[&id].state == "paused" && !jobs.active[&id].cancelled {
                            drop(lock.take());
                            jobs = RUNTIME_DDL_CHANGED
                                .wait_while(jobs, |jobs| {
                                    let job = &jobs.active[&id];
                                    job.state == "paused" && !job.cancelled
                                })
                                .unwrap();
                            drop(jobs);
                            lock = Some(self.lock_mlog_add(owner, id, &db, &base, &pending)?);
                            jobs = RUNTIME_DDL_JOBS.lock().unwrap();
                        }
                        let job = jobs.active.get_mut(&id).unwrap();
                        if pending.Columns.len() == log.Columns.len() + columns.len()
                            && state == astersql_meta_model::StateWriteReorganization
                        {
                            job.table_info = None;
                        }
                        if job.cancelled {
                            return Err(SessionError::new("[ddl:8214]Cancelled DDL job"));
                        }
                    }
                }
            }
            // This atomic DDL bypasses the normal schema sync loop. Fence
            // writers before publishing the first (delete-only) transition.
            let gate = mlog::publication_gate(&self.domain, log.ID);
            let _publication = if astersql_sessionctx_vardef::IsMDLEnabled()
                && let Some(manager) = self.domain.schema_coordinator()
            {
                astersql_testkit_testfailpoint::inject_value(
                    "github.com/pingcap/tidb/pkg/ddl/beforeWaitSchemaSynced",
                    &name.L,
                );
                loop {
                    let guard = gate.lock().unwrap();
                    let job = Arc::new(astersql_session_sessmgr::mdldef::JobMDL {
                        ver: self.domain.info_schema().SchemaMetaVersion() + 1,
                        table_ids: HashSet::from([log.ID]),
                    });
                    let mut jobs = HashMap::from([(id, job)]);
                    manager.CheckOldRunningTxn(&mut jobs);
                    if jobs.contains_key(&id) {
                        break Some(guard);
                    }
                    drop(guard);
                    if runtime_ddl_cancelled(id) {
                        return Err(SessionError::new("[ddl:8214]Cancelled DDL job"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            } else {
                None
            };
            self.domain
                .ddl_add_mlog_columns(&db, &base, &log, &columns, &cancelled)
                .map_err(|e| session_error("ALTER MATERIALIZED VIEW LOG ADD COLUMN", e))
        })();
        if lock.is_some() {
            astersql_testkit_testfailpoint::inject_value(
                "github.com/pingcap/tidb/pkg/ddl/beforeWaitSchemaSynced",
                &name.L,
            );
        }
        guard.finish(&result);
        drop(lock);
        result
    }

    fn lock_mlog_add(
        &self,
        owner: u64,
        id: i64,
        db: &str,
        base: &astersql_meta_model::TableInfo,
        log: &astersql_meta_model::TableInfo,
    ) -> SessionResult<system_session::RefreshLock> {
        let conflict = format!(
            "[executor:8182]cannot alter materialized view log on {db}.{}: materialized view refresh is running, please retry later",
            base.Name.O
        );
        loop {
            if let Some(lock) =
                system_session::RefreshLock::acquire(&self.domain, owner, base.DBID, base.ID)
            {
                update_runtime_ddl_detail(id, "running");
                return Ok(lock);
            }
            // A StateNone proxy can follow another sub-job that already
            // staged a column. Only a pristine job may surrender its claim.
            if log
                .Columns
                .iter()
                .all(|c| c.State == astersql_meta_model::StatePublic)
            {
                RUNTIME_DDL_JOBS
                    .lock()
                    .unwrap()
                    .active
                    .get_mut(&id)
                    .unwrap()
                    .cancelled = true;
                return Err(SessionError::new(conflict));
            }
            // Expected wait for the running ADD COLUMN or multi-schema parent.
            // Retry here without passing through DDL failure accounting.
            update_runtime_ddl_detail(id, &conflict);
            astersql_testkit_testfailpoint::inject_value(
                "github.com/pingcap/tidb/pkg/ddl/mlogAddColumnRefreshLockWait",
                &id.to_string(),
            );
        }
    }

    pub(super) fn execute_alter_mlog_purge(
        &self,
        statement: &ast::AlterMaterializedViewLogStmt,
        purge: Option<&ast::MLogPurgeClause>,
    ) -> SessionResult<()> {
        let target = statement
            .Table
            .as_ref()
            .ok_or_else(|| SessionError::new("ALTER MATERIALIZED VIEW LOG has no base table"))?;
        let database = if target.Schema.L.is_empty() {
            self.current_database()
        } else {
            target.Schema.L.clone()
        };
        let base = self
            .domain
            .table_by_name(&database, &target.Name.L)
            .map_err(|e| session_error("resolve base table", e))?;
        let name = astersql_meta_model::MaterializedViewLogTableName(&base.Name);
        let log = self
            .domain
            .table_by_name(&database, &name.L)
            .map_err(|e| session_error("resolve materialized view log", e))?;
        let mut info = log
            .MaterializedViewLog
            .clone()
            .filter(|l| l.BaseTableID == base.ID)
            .ok_or_else(|| {
                SessionError::new("materialized view log metadata does not match base table")
            })?;
        self.check_materialized_alter_privilege(&database, &name)?;
        (info.PurgeMethod, info.PurgeStartWith, info.PurgeNext) =
            self.mlog_purge_metadata(purge, false)?;
        let update = purge.is_some_and(|p| p.StartWith.is_some() || p.Next.is_some());
        let mode = astersql_parser_mysql::r#const::GetSQLMode(&self.state.borrow().sql_mode)
            .map_err(|e| session_error("parse MLog purge SQL mode", e))?;
        if update {
            info.PurgeScheduleSQLMode = mode;
        }
        self.submit_normal_action(
            &database,
            &name.L,
            astersql_meta_model::group_3::ACTION_ALTER_MATERIALIZED_VIEW_LOG_PURGE,
            serde_json::json!({
                "purge_method": info.PurgeMethod,
                "purge_start_with": info.PurgeStartWith,
                "purge_next": info.PurgeNext,
                "purge_schedule_sql_mode": mode.0,
                "update_purge_schedule": update,
            }),
        )?;

        self.update_materialized_schedule(
            super::mv_service::Task::Purge,
            &database,
            &log,
            &info.PurgeStartWith,
            &info.PurgeNext,
            info.PurgeScheduleSQLMode,
        )
    }

    fn check_materialized_alter_privilege(
        &self,
        database: &str,
        name: &ast::CIStr,
    ) -> SessionResult<()> {
        if let Some(user) = self.login_user.as_deref() {
            let host = self
                .authenticated_host
                .as_deref()
                .or(self.login_host.as_deref())
                .unwrap_or("%");
            if !runtime_privilege_handle(&self.domain)
                .Get()
                .RequestVerification(
                    &self.active_roles.borrow(),
                    user,
                    host,
                    database,
                    &name.L,
                    "",
                    astersql_privilege_privileges::AlterPriv,
                )
            {
                return Err(SessionError::new(format!(
                    "[planner:1142]ALTER command denied to user '{user}'@'{host}' for table '{}'",
                    name.O
                )));
            }
        }
        Ok(())
    }

    pub(super) fn execute_drop_mlog(
        &self,
        stmt: &ast::DropMaterializedViewLogStmt,
    ) -> SessionResult<()> {
        let target = stmt
            .Table
            .as_ref()
            .ok_or_else(|| SessionError::new("missing materialized view log base"))?;
        let db = if target.Schema.L.is_empty() {
            self.current_database()
        } else {
            target.Schema.L.clone()
        };

        let name = astersql_meta_model::MaterializedViewLogTableName(&target.Name);
        if let Some(user) = self.login_user.as_deref() {
            let host = self
                .authenticated_host
                .as_deref()
                .or(self.login_host.as_deref())
                .unwrap_or("%");
            if !runtime_privilege_handle(&self.domain)
                .Get()
                .RequestVerification(
                    &self.active_roles.borrow(),
                    user,
                    host,
                    &db,
                    &name.L,
                    "",
                    astersql_privilege_privileges::DropPriv,
                )
            {
                return Err(SessionError::new(format!(
                    "[planner:1142]DROP command denied to user '{user}'@'{host}' for table '{}'",
                    name.O
                )));
            }
        }
        if stmt.IfExists && self.resolve_runtime_table(&db, &name.L).is_none() {
            return Ok(());
        }
        self.submit_normal_action(
            &db,
            &name.L,
            astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW_LOG,
            serde_json::json!({"identifiers":[{"Schema":ast::NewCIStr(&db),"Name":name}]}),
        )
    }

    pub(super) fn execute_drop_mview(
        &self,
        statement: &ast::DropMaterializedViewStmt,
    ) -> SessionResult<()> {
        let view = statement
            .ViewName
            .as_ref()
            .ok_or_else(|| SessionError::new("missing materialized view name"))?;
        let db = if view.Schema.L.is_empty() {
            self.current_database()
        } else {
            view.Schema.L.clone()
        };
        if let Some(user) = self.login_user.as_deref() {
            let host = self
                .authenticated_host
                .as_deref()
                .or(self.login_host.as_deref())
                .unwrap_or("%");
            if !runtime_privilege_handle(&self.domain)
                .Get()
                .RequestVerification(
                    &self.active_roles.borrow(),
                    user,
                    host,
                    &db,
                    &view.Name.L,
                    "",
                    astersql_privilege_privileges::DropPriv,
                )
            {
                return Err(SessionError::new(format!(
                    "[planner:1142]DROP command denied to user '{user}'@'{host}' for table '{}'",
                    view.Name.O
                )));
            }
        }
        if statement.IfExists
            && self
                .snapshot_table(&self.domain.info_schema(), &db, &view.Name.L)
                .is_none()
        {
            return Ok(());
        }
        if let Some(error) = self
            .resolve_runtime_table(&db, &view.Name.L)
            .and_then(|t| astersql_ddl::persistent_masking_actions::drop_mview_dependency_error(&t))
        {
            return Err(SessionError::new(error));
        }
        self.submit_normal_action(
            &db,
            &view.Name.L,
            astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW,
            serde_json::json!({
                "identifiers":[{"Schema":ast::NewCIStr(&db),"Name":view.Name}],
                "fk_check":self.state.borrow().foreign_key_checks,
            }),
        )
    }

    pub(super) fn execute_alter_mview(
        &self,
        statement: &ast::AlterMaterializedViewStmt,
        action: &ast::AlterMaterializedViewAction,
    ) -> SessionResult<()> {
        let target = statement
            .ViewName
            .as_ref()
            .ok_or_else(|| SessionError::new("ALTER MATERIALIZED VIEW has no target"))?;
        let database = if target.Schema.L.is_empty() {
            self.current_database()
        } else {
            target.Schema.L.clone()
        };
        let view = self
            .domain
            .table_by_name(&database, &target.Name.L)
            .map_err(|e| session_error("resolve materialized view", e))?;
        if view.MaterializedView.is_none() {
            return Err(SessionError::new(format!(
                "{}.{} is not a materialized view",
                database, target.Name.O
            )));
        }
        self.check_materialized_alter_privilege(&database, &view.Name)?;
        let mode = astersql_parser_mysql::r#const::GetSQLMode(&self.state.borrow().sql_mode)
            .map_err(|e| session_error("parse materialized view SQL mode", e))?;
        if action.Tp == ast::AlterMaterializedViewActionType::Attributes {
            let (warning, overdue, failed) = super::mview_create::attributes(&action.Attributes)?;
            self.submit_normal_action(&database,&view.Name.L,astersql_meta_model::group_3::ACTION_ALTER_MATERIALIZED_VIEW_ATTRIBUTES,
                serde_json::json!({"alert_warning_sec":warning,"alert_overdue_sec":overdue,"alert_refresh_failed":failed}))?;
            self.domain
                .refresh_materialized_view_metadata()
                .map_err(|e| session_error("reload materialized view attributes", e))?;
            return Ok(());
        }
        if action.Tp == ast::AlterMaterializedViewActionType::Comment {
            let mut warnings = Vec::new();
            let comment = astersql_ddl::executor::validate_comment_length(
                &action.Comment,
                2048,
                &mut warnings,
            );
            if !warnings.is_empty() {
                let message = format!(
                    "Comment for table '{}' is too long (max = 2048)",
                    view.Name.O
                );
                if mode.HasStrictMode() {
                    return Err(SessionError::new(message));
                }
                self.set_warning_with_code(1628, message);
            }
            self.submit_normal_action(
                &database,
                &view.Name.L,
                astersql_meta_model::group_3::ACTION_MODIFY_TABLE_COMMENT,
                serde_json::json!({"comment":comment}),
            )?;
            self.domain
                .refresh_materialized_view_metadata()
                .map_err(|e| session_error("reload materialized view comment", e))?;
            return Ok(());
        }
        let refresh = action
            .Refresh
            .as_ref()
            .ok_or_else(|| SessionError::new("missing refresh clause"))?;
        if refresh.Method != ast::MViewRefreshMethod::Fast {
            return Err(SessionError::new("unknown refresh method"));
        }
        let (start, next) =
            self.schedule_metadata(refresh.StartWith.as_ref(), refresh.Next.as_ref(), "REFRESH")?;
        self.submit_normal_action(
            &database,
            &view.Name.L,
            astersql_meta_model::group_3::ACTION_ALTER_MATERIALIZED_VIEW_REFRESH,
            serde_json::json!({
                "refresh_method":"FAST", "refresh_start_with":start, "refresh_next":next,
                "refresh_schedule_sql_mode":mode.0,
                "update_refresh_schedule":refresh.StartWith.is_some() || refresh.Next.is_some(),
            }),
        )?;
        self.update_materialized_schedule(
            super::mv_service::Task::Refresh,
            &database,
            &view,
            &start,
            &next,
            mode,
        )
    }

    // Metadata is committed before touching the maintenance row. Lock contention
    // in a concurrent refresh or purge must not roll back the completed job.
    fn update_materialized_schedule(
        &self,
        task: super::mv_service::Task,
        database: &str,
        table: &astersql_meta_model::TableInfo,
        start: &str,
        next: &str,
        mode: astersql_parser_mysql::r#const::SQLMode,
    ) -> SessionResult<()> {
        use super::mv_service::Task;
        let (info_table, key, column) = task.schedule();
        let (operation, kind) = match task {
            Task::Purge => ("alter materialized view log purge", "purge"),
            Task::Refresh => ("alter materialized view refresh", "refresh"),
        };
        let (seconds, apply) = super::system_session::derive_materialized_schedule(
            database,
            &table.Name.O,
            start,
            next,
            mode,
            operation,
        )
        .map_err(SessionError::new)?;
        if !apply {
            return Ok(());
        }
        let maintenance = ConcreteSession::new(Arc::clone(&self.domain));
        let id = table.ID;
        let next = seconds.map_or_else(|| "NULL".to_owned(), |s| s.to_string());
        mview_refresh::sql(&maintenance, "BEGIN PESSIMISTIC")?;
        let result = (|| {
            let rows = mview_refresh::rows(
                &maintenance,
                &format!(
                    "SELECT {key} FROM mysql.{info_table} WHERE {key}={id} FOR UPDATE WAIT 10"
                ),
            )?;
            if rows.is_empty() {
                return Err(SessionError::new(format!(
                    "{operation}: {kind} info row missing in mysql.{info_table}"
                )));
            }
            mview_refresh::sql(
                &maintenance,
                &format!("UPDATE mysql.{info_table} SET {column}={next} WHERE {key}={id}"),
            )?;
            mview_refresh::sql(&maintenance, "COMMIT")
        })();
        if let Err(error) = result {
            let _ = mview_refresh::sql(&maintenance, "ROLLBACK");
            let message = error.to_string().to_ascii_lowercase();
            if message.contains("lock wait timeout")
                || message.contains("lock acquire fail and nowait")
            {
                self.set_warning(format!("{operation}: metadata updated but failed to update mysql.{info_table}.{column} within 10s due to row lock contention; please retry later if immediate reschedule is needed"));
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn execute_create_materialized_view_log(
        &self,
        statement: &ast::CreateMaterializedViewLogStmt,
    ) -> SessionResult<()> {
        let target = statement
            .Table
            .as_ref()
            .ok_or_else(|| SessionError::new("CREATE MATERIALIZED VIEW LOG has no base table"))?;
        let database = if target.Schema.L.is_empty() {
            self.current_database()
        } else {
            target.Schema.L.clone()
        };
        let base = self
            .resolve_runtime_table(&database, &target.Name.L)
            .ok_or_else(|| {
                SessionError::new(format!(
                    "[schema:1146]Table '{}.{}' doesn't exist",
                    database, target.Name.O
                ))
            })?;
        let log_name = astersql_meta_model::MaterializedViewLogTableName(&base.Name);
        if base.Partition.is_some() {
            return Err(SessionError::new(
                "CREATE MATERIALIZED VIEW LOG on partition table is unsupported",
            ));
        }
        if base.View.is_some()
            || base.Sequence.is_some()
            || base.MaterializedViewLog.is_some()
            || base.MaterializedView.as_ref().is_some_and(|mv| {
                base.State != astersql_meta_model::StatePublic || !mv.GetInitBuildState().IsReady()
            })
            || base.MaterializedViewShadow.is_some()
            || base.TempTableType != astersql_meta_model::TempTableNone
        {
            return Err(SessionError::new(
                "CREATE MATERIALIZED VIEW LOG requires a base table",
            ));
        }
        if self.domain.table_by_name(&database, &log_name.L).is_ok() {
            return self.mview_duplicate(&database, &log_name.O, statement.IfNotExists);
        }
        let (purge_method, purge_start_with, purge_next) =
            self.mlog_purge_metadata(statement.Purge.as_ref(), true)?;
        let purge_sql_mode =
            astersql_parser_mysql::r#const::GetSQLMode(&self.state.borrow().sql_mode)
                .map_err(|error| session_error("parse MLog purge SQL mode", error))?;
        let alert_rows = statement
            .AccumulationAlert
            .as_ref()
            .map(|alert| {
                u64::try_from(alert.Rows).map_err(|_| SessionError::new("invalid ALERT ROWS value"))
            })
            .transpose()?;
        let mut columns = Vec::with_capacity(statement.Cols.len() + 2);
        let mut seen = HashSet::new();
        for name in &statement.Cols {
            if name.L
                == astersql_meta_model::MaterializedViewLogDMLTypeColumnName.to_ascii_lowercase()
                || name.L
                    == astersql_meta_model::MaterializedViewLogOldNewColumnName.to_ascii_lowercase()
            {
                return Err(SessionError::new(format!(
                    "reserved MLog column {}",
                    name.O
                )));
            }
            if !seen.insert(name.L.clone()) {
                return Err(SessionError::new(format!(
                    "duplicate MLog column {}",
                    name.O
                )));
            }
            let base_column = base
                .Columns
                .iter()
                .find(|column| column.Name.L == name.L)
                .ok_or_else(|| SessionError::new(format!("unknown MLog column {}", name.O)))?;
            if base_column.GetType() == astersql_parser_mysql::r#type::TypeJSON {
                return Err(SessionError::new(format!(
                    "MLog does not support JSON column {}",
                    name.O
                )));
            }
            if astersql_parser_types::IsTypeBlob(base_column.GetType())
                && base_column.FieldType.GetCharset() == astersql_parser_charset::CharsetBin
            {
                return Err(SessionError::new(format!(
                    "MLog does not support BLOB column {}",
                    name.O
                )));
            }
            let mut field_type = base_column.FieldType.clone();
            field_type.DelFlag(
                astersql_parser_mysql::r#type::PriKeyFlag
                    | astersql_parser_mysql::r#type::UniqueKeyFlag
                    | astersql_parser_mysql::r#type::MultipleKeyFlag
                    | astersql_parser_mysql::r#type::AutoIncrementFlag
                    | astersql_parser_mysql::r#type::OnUpdateNowFlag,
            );
            columns.push(ast::ColumnDef {
                Name: ast::ColumnName {
                    Name: name.clone(),
                    ..Default::default()
                },
                Tp: field_type,
                Options: Vec::new(),
            });
        }
        for (name, tp, flen) in [
            (
                astersql_meta_model::MaterializedViewLogDMLTypeColumnName,
                astersql_parser_mysql::r#type::TypeVarchar,
                1,
            ),
            (
                astersql_meta_model::MaterializedViewLogOldNewColumnName,
                astersql_parser_mysql::r#type::TypeTiny,
                4,
            ),
        ] {
            let mut field_type = astersql_parser_types::NewFieldType(tp);
            field_type.SetFlen(flen);
            field_type.SetFlag(astersql_parser_mysql::r#type::NotNullFlag);
            columns.push(ast::ColumnDef {
                Name: ast::ColumnName {
                    Name: ast::NewCIStr(name),
                    ..Default::default()
                },
                Tp: field_type,
                Options: Vec::new(),
            });
        }
        let create = ast::CreateTableStmt {
            Table: ast::TableName {
                Schema: ast::NewCIStr(&database),
                Name: log_name.clone(),
                ..Default::default()
            },
            Cols: columns,
            Options: statement.Options.clone(),
            ..Default::default()
        };
        let context =
            astersql_meta_metabuild::NewContext::<(), std::convert::Infallible>(Vec::new());
        let mut log = astersql_ddl::BuildTableInfoFromAST(&context, &create)
            .map_err(|error| session_error("build materialized view log", error))?;
        log.MaterializedViewLog = Some(astersql_meta_model::MaterializedViewLogInfo {
            BaseTableID: base.ID,
            Columns: statement.Cols.clone(),
            PurgeMethod: purge_method,
            PurgeStartWith: purge_start_with.clone(),
            PurgeNext: purge_next.clone(),
            PurgeScheduleSQLMode: purge_sql_mode,
            LogAccumulationAlertRows: alert_rows,
            ..Default::default()
        });
        // Output logs must be published by the owner under the refresh lock.
        if base.MaterializedView.is_some() {
            use astersql_meta_model::group_3::{
                ACTION_CREATE_MATERIALIZED_VIEW_LOG, InvolvingSchemaInfo, Job,
            };
            log.DBID = base.DBID;
            log.State = astersql_meta_model::SchemaState::None;
            let mut job = Job {
                tp: ACTION_CREATE_MATERIALIZED_VIEW_LOG,
                check_schema_read_only: !self.can_bypass_restricted_read_only(false),
                schema_id: base.DBID,
                schema_name: database.to_lowercase(),
                table_name: log.Name.L.clone(),
                sql_mode: purge_sql_mode.0 as u64,
                involving_schema_info: [&base.Name, &log.Name]
                    .into_iter()
                    .map(|name| InvolvingSchemaInfo {
                        database: database.to_lowercase(),
                        table: name.L.clone(),
                        ..Default::default()
                    })
                    .collect(),
                raw_args: serde_json::to_vec(&serde_json::json!({"table_info":log}))
                    .map_err(|e| session_error("encode output log", e))?,
                ..Default::default()
            };
            self.domain
                .ddl()
                .ok_or_else(|| SessionError::new("normal DDL service unavailable"))?
                .submit_persistent_job(&mut job)
                .map_err(SessionError::new)?;
            self.domain
                .refresh_materialized_view_metadata()
                .map_err(|e| session_error("reload output log", e))?;
            return self.update_self_version_with_retry();
        }
        let next_purge_unix_seconds = if let Some(purge) = &statement.Purge {
            let next = purge
                .Next
                .as_ref()
                .map(|expr| mlog_schedule_unix_seconds(self, expr))
                .transpose()?
                .flatten();
            let start = purge
                .StartWith
                .as_ref()
                .map(|expr| mlog_schedule_unix_seconds(self, expr))
                .transpose()?
                .flatten();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|error| session_error("read MLog purge clock", error))?
                .as_secs() as i64;
            start
                .filter(|start| *start >= now.saturating_add(10))
                .or(next)
        } else {
            None
        };
        #[cfg(test)]
        astersql_testkit_testfailpoint::inject_value("beforeCreateMViewSubmit", &log_name.L);
        match self.domain.ddl_create_materialized_view_log(
            &database,
            &base.Name.L,
            log,
            next_purge_unix_seconds,
        ) {
            Err(astersql_domain::DomainError::Ddl(message))
                if message == "materialized view log already exists"
                    || message == format!("table {database}.{} already exists", log_name.L) =>
            {
                self.mview_duplicate(&database, &log_name.O, statement.IfNotExists)
            }
            result => result.map_err(|error| session_error("create materialized view log", error)),
        }
    }
}
