// Copyright 2026 AsterSQL.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use astersql_domain::Domain;
use astersql_mvservice::{
    metrics_reporter::PrometheusReporter,
    server_maintainer::{
        Cancellation, ServerDiscovery, ServerInfo, latest_server_infos_by_instance,
    },
    service::{MLogPurgeTask, MVMetricsReporter, MVServiceMetricsSnapshot, MViewTask},
    task_handler::{ERR_MV_TASK_CANCELED_MANUALLY, MVTaskHandler, SessionPool},
    time_proxy::{Timestamp, unix},
};

use super::{ConcreteSession, SessionError, SessionResult, ast, mview_refresh};

#[derive(Clone, Copy)]
enum Task {
    Refresh,
    Purge,
}

impl Task {
    fn schedule(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Refresh => (
                "tidb_mview_refresh_info",
                "MVIEW_ID",
                "NEXT_REFRESH_UNIX_SECONDS",
            ),
            Self::Purge => ("tidb_mlog_purge_info", "MLOG_ID", "NEXT_PURGE_UNIX_SECONDS"),
        }
    }

    fn resolve_next(self, table: &astersql_meta_model::TableInfo) -> SessionResult<Option<i64>> {
        let (expression, mode) = match self {
            Self::Refresh => table
                .MaterializedView
                .as_ref()
                .map(|info| (info.RefreshNext.as_str(), info.RefreshScheduleSQLMode)),
            Self::Purge => table
                .MaterializedViewLog
                .as_ref()
                .map(|info| (info.PurgeNext.as_str(), info.PurgeScheduleSQLMode)),
        }
        .ok_or_else(|| {
            SessionError::new("materialized maintenance schedule metadata is invalid")
        })?;
        if expression.trim().is_empty() {
            return Ok(None);
        }
        let mut parser = astersql_parser::New();
        parser.SetSQLMode(mode);
        let statement = parser
            .ParseOneStmt(&format!("SELECT {expression}"), "", "")
            .map_err(|error| SessionError::new(format!("parse maintenance NEXT: {error}")))?;
        let expression = statement
            .as_any()
            .downcast_ref::<ast::SelectStmt>()
            .and_then(|select| select.Fields.Fields.first())
            .and_then(|field| field.Expr.as_ref())
            .ok_or_else(|| SessionError::new("maintenance NEXT expression is missing"))?;
        super::mview_ddl::mlog_schedule_unix_seconds_with_mode(expression, mode)
    }
}

pub(super) struct SqlMaintenance {
    domain: Weak<Domain>,
    reporter: PrometheusReporter,
}

impl SqlMaintenance {
    pub(super) fn new(domain: &Arc<Domain>) -> Arc<Self> {
        Arc::new(Self {
            domain: Arc::downgrade(domain),
            reporter: PrometheusReporter::default(),
        })
    }

    fn domain(&self) -> Result<Arc<Domain>, String> {
        self.domain
            .upgrade()
            .filter(|domain| !domain.is_closed())
            .ok_or_else(|| "materialized view maintenance Domain is closed".to_owned())
    }

    fn with_session<T>(
        &self,
        cancel: &Cancellation,
        operation: impl FnOnce(&ConcreteSession) -> SessionResult<T>,
    ) -> Result<T, String> {
        if cancel.is_canceled() {
            return Err("materialized view maintenance has stopped".to_owned());
        }
        let session = ConcreteSession::new(self.domain()?);
        session.SetInRestrictedSQL(true);
        mview_refresh::sql(&session, "SET transaction_isolation='READ-COMMITTED'")
            .and_then(|()| operation(&session))
            .map_err(|error| error.to_string())
    }

    fn load(
        &self,
        cancel: &Cancellation,
        task: Task,
    ) -> Result<impl Iterator<Item = (i64, Timestamp)>, String> {
        let (table, id, next) = task.schedule();
        let rows = self.with_session(cancel, |session| {
            mview_refresh::rows(
                session,
                &format!("SELECT {id}, {next} FROM mysql.{table} WHERE {next} IS NOT NULL"),
            )
        })?;
        rows.iter()
            .map(|row| {
                let [id, seconds] = row.as_slice() else {
                    return Err("invalid MV schedule row".to_owned());
                };
                let id = id.parse::<i64>().map_err(|error| error.to_string())?;
                let seconds = seconds.parse::<i64>().map_err(|error| error.to_string())?;
                Ok((id, unix(seconds, 0)))
            })
            .collect::<Result<Vec<_>, String>>()
            .map(Vec::into_iter)
    }

    fn execute(
        &self,
        cancel: &Cancellation,
        task: Task,
        id: i64,
    ) -> Result<Option<Timestamp>, String> {
        let result = self.with_session(cancel, |session| {
            if id <= 0 {
                return Err(SessionError::new(
                    "materialized maintenance target id is invalid",
                ));
            }
            let schema = session.domain().info_schema();
            let Some(object) = schema.TableByID(id) else {
                return Ok(None);
            };
            let (statement, target) = match task {
                Task::Refresh => ("REFRESH MATERIALIZED VIEW", object),
                Task::Purge => {
                    let log = object
                        .ModelMeta()
                        .map_err(|e| SessionError::new(e.to_string()))?;
                    let base_id = log
                        .MaterializedViewLog
                        .as_ref()
                        .filter(|info| info.BaseTableID > 0)
                        .map(|info| info.BaseTableID)
                        .ok_or_else(|| {
                            SessionError::new("materialized view log metadata is invalid")
                        })?;
                    let base = schema.TableByID(base_id).ok_or_else(|| {
                        SessionError::new("materialized view base table not found")
                    })?;
                    ("PURGE MATERIALIZED VIEW LOG ON", base)
                }
            };
            let database = astersql_infoschema::SchemaByTable(schema.as_ref(), target.Meta())
                .ok_or_else(|| SessionError::new("materialized maintenance schema is missing"))?;
            let target = format!(
                "{}.{}",
                mview_refresh::ident(&database.name.original),
                mview_refresh::ident(&target.Meta().name.original)
            );
            let sql = match task {
                Task::Refresh => format!("{statement} {target} FAST"),
                Task::Purge => format!("{statement} {target}"),
            };
            mview_refresh::sql(session, &sql)?;
            let (table, id_column, next) = task.schedule();
            let rows = mview_refresh::rows(
                session,
                &format!(
                    "SELECT {next} FROM mysql.{table} WHERE {id_column}={id} AND {next} IS NOT NULL"
                ),
            )?;
            schedule_seconds(rows.first()).map(|seconds| seconds.map(|seconds| unix(seconds, 0)))
        });
        result.map_err(|error| {
            if error.contains(ERR_MV_TASK_CANCELED_MANUALLY)
                || error.contains("MLog purge job was canceled")
            {
                ERR_MV_TASK_CANCELED_MANUALLY.to_owned()
            } else {
                error
            }
        })
    }

    fn backoff(
        &self,
        cancel: &Cancellation,
        task: Task,
        id: i64,
        cooldown: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        if id <= 0 {
            return Err("materialized maintenance backoff target id is invalid".to_owned());
        }
        i64::try_from(cooldown.div_euclid(1_000_000_000)).map_err(|error| error.to_string())?;
        self.with_session(cancel, |session| {
            let (table, id_column, next) = task.schedule();
            mview_refresh::sql(session, "BEGIN PESSIMISTIC")?;
            let result = (|| {
                let rows = match mview_refresh::rows(
                    session,
                    &format!(
                        "SELECT {next} FROM mysql.{table} WHERE {id_column}={id} FOR UPDATE NOWAIT"
                    ),
                ) {
                    Ok(rows) => rows,
                    Err(error) if error.to_string().contains("[tikv:3572]") => {
                        return Ok((false, None));
                    }
                    Err(error) => return Err(error),
                };
                let Some(row) = rows.first() else {
                    return Ok((false, None));
                };
                if schedule_seconds(Some(row))?.is_none() {
                    mview_refresh::sql(session, "COMMIT")?;
                    return Ok((true, None));
                }
                let schema = session.domain().info_schema();
                let derived = schema.TableByID(id).map(|table| {
                    let metadata = table
                        .ModelMeta()
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    task.resolve_next(&metadata)
                });
                let applied = match derived {
                    Some(Ok(seconds)) => seconds.map(|seconds| unix(seconds, 0).max(cooldown)),
                    Some(Err(error)) => {
                        super::BgLogger().log(
                            super::LogLevel::Warn,
                            "derive maintenance NEXT after manual cancellation",
                            [super::LogField::String("error".into(), error.to_string())],
                        );
                        Some(cooldown)
                    }
                    None => Some(cooldown),
                };
                let value = applied.map_or_else(
                    || "NULL".to_owned(),
                    |value| value.div_euclid(1_000_000_000).to_string(),
                );
                mview_refresh::sql(
                    session,
                    &format!("UPDATE mysql.{table} SET {next}={value} WHERE {id_column}={id}"),
                )?;
                mview_refresh::sql(session, "COMMIT")?;
                Ok((true, applied))
            })();
            if !matches!(result, Ok((true, _))) {
                let _ = mview_refresh::sql(session, "ROLLBACK");
            }
            result
        })
    }
}

fn schedule_seconds(row: Option<&Vec<String>>) -> SessionResult<Option<i64>> {
    row.and_then(|row| row.first())
        .filter(|value| value.as_str() != "<nil>" && !value.eq_ignore_ascii_case("null"))
        .map(|value| {
            value
                .parse::<i64>()
                .map_err(|error| SessionError::new(error.to_string()))
        })
        .transpose()
}

fn from_server(info: astersql_domain_serverinfo::ServerInfo) -> ServerInfo {
    let info = info.StaticInfo;
    ServerInfo {
        id: info.ID,
        ip: info.IP,
        port: info.Port,
        start_timestamp: info.StartTimestamp,
    }
}

impl ServerDiscovery for SqlMaintenance {
    fn get_server_info(&self) -> Result<ServerInfo, String> {
        let domain = self.domain()?;
        Ok(domain.server_info_syncer().map_or_else(
            || ServerInfo {
                id: "standalone".to_owned(),
                ..Default::default()
            },
            |syncer| from_server(syncer.lock().unwrap().GetLocalServerInfo()),
        ))
    }

    fn get_all_server_info(
        &self,
        cancel: &Cancellation,
    ) -> Result<BTreeMap<String, ServerInfo>, String> {
        let domain = self.domain()?;
        if cancel.is_canceled() {
            return Err("server discovery canceled".into());
        }
        let servers = if let Some(syncer) = domain.server_info_syncer() {
            syncer
                .lock()
                .unwrap()
                .GetAllServerInfo(astersql_domain_serverinfo::Context::Background())
                .map_err(|error| error.to_string())?
                .into_values()
                .map(from_server)
                .collect()
        } else {
            vec![self.get_server_info()?]
        };
        Ok(latest_server_infos_by_instance(servers))
    }
}

impl SessionPool for SqlMaintenance {}

impl MVMetricsReporter for SqlMaintenance {
    fn report_metrics(&self, snapshot: MVServiceMetricsSnapshot) {
        self.reporter.report_metrics(snapshot);
    }

    fn observe_task_duration(&self, task_type: &str, result: &str, duration: Duration) {
        self.reporter
            .observe_task_duration(task_type, result, duration);
    }

    fn observe_run_event(&self, event: &str) {
        self.reporter.observe_run_event(event);
    }
}

impl MVTaskHandler for SqlMaintenance {
    fn refresh_mv(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        id: i64,
    ) -> Result<Option<Timestamp>, String> {
        self.execute(ctx, Task::Refresh, id)
    }

    fn purge_mv_log(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        id: i64,
    ) -> Result<Option<Timestamp>, String> {
        self.execute(ctx, Task::Purge, id)
    }

    fn try_backoff_refresh_manual_cancel(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        id: i64,
        next: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        self.backoff(ctx, Task::Refresh, id, next)
    }

    fn try_backoff_purge_manual_cancel(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        id: i64,
        next: Timestamp,
    ) -> Result<(bool, Option<Timestamp>), String> {
        self.backoff(ctx, Task::Purge, id, next)
    }

    fn load_all_tidb_mv_log_purge(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogPurgeTask>, String> {
        Ok(self
            .load(ctx, Task::Purge)?
            .map(|(id, next)| (id, MLogPurgeTask::new(id, next)))
            .collect())
    }

    fn load_all_tidb_mv_refresh(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MViewTask>, String> {
        Ok(self
            .load(ctx, Task::Refresh)?
            .map(|(id, next)| (id, MViewTask::new(id, next)))
            .collect())
    }
}

pub(super) fn register(domain: &Arc<Domain>) -> SessionResult<()> {
    let helper = SqlMaintenance::new(domain);
    domain
        .register_mv_service(helper.clone(), helper)
        .map_err(|error| SessionError::new(error.to_string()))
}

#[cfg(test)]
#[path = "mv_service_test.rs"]
mod tests;
