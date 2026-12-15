// Copyright 2026 AsterSQL.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

use astersql_domain::{
    Domain,
    domain::{ProcessInfo, SystemProcess},
};
use astersql_mvservice::{
    metrics_reporter::PrometheusReporter,
    server_maintainer::{
        Cancellation, ServerDiscovery, ServerInfo, latest_server_infos_by_instance,
    },
    service::{
        MLogPurgeTask, MVMetricsReporter, MVServiceMetricsSnapshot, MViewTask,
        RefreshAlertIdentity, RefreshAlertState,
    },
    service_settings::DEFAULT_MV_HISTORY_GC_MAX_RECORDS,
    task_handler::{
        ERR_MV_TASK_CANCELED_MANUALLY, MLogAccumulationTask, MLogAnalyzeTask, MVTaskHandler,
        SessionPool,
    },
    time_proxy::{Timestamp, unix, unix_milli},
};

use astersql_sessiontxn_staleread::{TSO_LOGICAL_BITS, extract_physical};
use astersql_statistics_handle_autoanalyze_exec::{
    CheckAutoAnalyzeWindow, TIDB_AUTO_ANALYZE_END_TIME, TIDB_AUTO_ANALYZE_START_TIME,
};
use astersql_statistics_handle_util::GLOBAL_AUTO_ANALYZE_PROCESS_LIST;
use astersql_util_sqlkiller::sqlkiller::{QueryInterrupted, SQLKiller};

use super::{
    ConcreteSession, SessionError, SessionResult, ast, dispatch::quote_argument, mview_refresh,
};

const HISTORY_BATCH_SIZE: u64 = 10_000;
const REFRESH_ALERT_BATCH_SIZE: usize = 128;
const HISTORY_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

fn need_analyze_mlog(
    stats: Option<&astersql_statistics_handle::TableStats>,
    ratio: f64,
) -> (bool, String) {
    let Some(stats) = stats else {
        return (false, String::new());
    };
    if stats.pseudo || stats.realtime_count < astersql_statistics::EffectiveAutoAnalyzeMinCnt() {
        return (false, String::new());
    }
    if stats.last_analyze_version == 0 {
        return (true, "mlog unanalyzed".to_owned());
    }
    if ratio == 0.0 {
        return (false, String::new());
    }
    let count = if stats.analyze_count > 0 {
        stats.analyze_count
    } else {
        stats.realtime_count
    };
    if count <= 0 || stats.modify_count as f64 / count as f64 <= ratio {
        return (false, String::new());
    }
    (
        true,
        format!(
            "too many mlog modifications({}/{}>{ratio})",
            stats.modify_count, count
        ),
    )
}

struct HistoryTable {
    table: &'static str,
    prefix: &'static str,
    status_index: &'static str,
    orphaned_reason: &'static str,
}

const REFRESH_HISTORY: HistoryTable = HistoryTable {
    table: "mysql.tidb_mview_refresh_hist",
    prefix: "REFRESH",
    status_index: "idx_refresh_status_start_time",
    orphaned_reason: "task heartbeat expired before refresh history finalize",
};

const PURGE_HISTORY: HistoryTable = HistoryTable {
    table: "mysql.tidb_mlog_purge_hist",
    prefix: "PURGE",
    status_index: "idx_purge_status_start_time",
    orphaned_reason: "task heartbeat expired before purge history finalize",
};

fn timestamp_literal(timestamp: Timestamp) -> SessionResult<String> {
    let micros = i64::try_from(timestamp.div_euclid(1000))
        .map_err(|error| SessionError::new(error.to_string()))?;
    let time = chrono::DateTime::from_timestamp_micros(micros)
        .ok_or_else(|| SessionError::new("invalid MV maintenance timestamp"))?;
    Ok(quote_argument(
        &time.format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
    ))
}

fn cutoff_millis(current_tso: u64, age: Duration) -> i64 {
    let physical = extract_physical(current_tso);
    physical
        .saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX))
        .max(0)
}

fn optional_number<T: std::str::FromStr>(value: &str) -> SessionResult<Option<T>>
where
    T::Err: std::fmt::Display,
{
    if value == "<nil>" || value.eq_ignore_ascii_case("null") {
        Ok(None)
    } else {
        value
            .parse()
            .map(Some)
            .map_err(|error: T::Err| SessionError::new(error.to_string()))
    }
}

fn optional_text(value: &str) -> Option<&str> {
    (!matches!(value.to_ascii_lowercase().as_str(), "null" | "<nil>")).then_some(value)
}

fn persisted_alert_snapshot_matches(value: &str, last_success_time: Option<Timestamp>) -> bool {
    let (Some(value), Some(last_success_time)) = (optional_text(value), last_success_time) else {
        return false;
    };
    let parsed = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S"));
    parsed.is_ok_and(|time| {
        i128::from(time.and_utc().timestamp_micros()) * 1_000 == last_success_time
    })
}

fn execute_history_batch(
    cancel: &Cancellation,
    session: &ConcreteSession,
    statement: &str,
) -> SessionResult<u64> {
    if cancel.is_canceled() {
        return Err(SessionError::new(
            "materialized view maintenance has stopped",
        ));
    }
    mview_refresh::sql(session, statement)?;
    Ok(session.session_vars.StmtCtx.AffectedRows())
}

fn execute_history_batches(
    cancel: &Cancellation,
    session: &ConcreteSession,
    statement: &str,
) -> SessionResult<()> {
    while execute_history_batch(cancel, session, statement)? >= HISTORY_BATCH_SIZE {}
    Ok(())
}

impl HistoryTable {
    fn reconcile_statement(&self, heartbeat_cutoff: &str) -> String {
        let Self {
            table,
            prefix,
            status_index,
            orphaned_reason,
        } = self;
        // Compare the datetime values as a signed microsecond difference.
        format!(
            "UPDATE {table} FORCE INDEX ({status_index})
             SET {prefix}_STATUS='orphaned',
                 {prefix}_END_TIME=IFNULL({prefix}_END_TIME,NOW(6)),
                 {prefix}_DURATION_SEC=IFNULL({prefix}_DURATION_SEC,CASE WHEN {prefix}_START_TIME IS NULL THEN NULL ELSE TIMESTAMPDIFF(MICROSECOND,{prefix}_START_TIME,NOW(6))/1000000.0 END),
                 {prefix}_FAILED_REASON=IFNULL({prefix}_FAILED_REASON,'{orphaned_reason}')
             WHERE {prefix}_STATUS='running'
               AND TIMESTAMPDIFF(MICROSECOND, COALESCE(LAST_HEARTBEAT_TIME,{prefix}_START_TIME), {heartbeat_cutoff})>0
             ORDER BY {prefix}_JOB_ID LIMIT {HISTORY_BATCH_SIZE}"
        )
    }

    fn delete_statement(&self, comparison: &str, limit: u64) -> String {
        let Self { table, prefix, .. } = self;
        format!(
            "DELETE FROM {table} WHERE ({prefix}_STATUS IS NULL OR {prefix}_STATUS<>'running')
             AND {prefix}_JOB_ID {comparison} ORDER BY {prefix}_JOB_ID LIMIT {limit}"
        )
    }

    fn purge_by_count(
        &self,
        cancel: &Cancellation,
        session: &ConcreteSession,
        max_records: u64,
    ) -> SessionResult<()> {
        if max_records == 0 || cancel.is_canceled() {
            return Ok(());
        }
        let count_sql = format!(
            "SELECT COUNT(*), MIN({}_JOB_ID) FROM {}",
            self.prefix, self.table
        );
        let rows = mview_refresh::rows(session, &count_sql)?;
        let Some([count, min_job_id]) = rows.first().map(Vec::as_slice) else {
            return Ok(());
        };
        let mut remaining = optional_number::<u64>(count)?
            .unwrap_or(0)
            .saturating_sub(max_records);
        let Some(min_job_id) = optional_number::<u64>(min_job_id)? else {
            return Ok(());
        };
        let comparison = format!(">= {min_job_id}");
        while remaining > 0 {
            let batch = remaining.min(HISTORY_BATCH_SIZE);
            let affected =
                execute_history_batch(cancel, session, &self.delete_statement(&comparison, batch))?;
            if affected < batch {
                break;
            }
            remaining = remaining.saturating_sub(affected);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Task {
    Refresh,
    Purge,
}

impl Task {
    pub(super) fn schedule(self) -> (&'static str, &'static str, &'static str) {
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

struct AnalyzeSystemProcess {
    id: u64,
    sql: String,
    killer: Arc<SQLKiller>,
}

impl SystemProcess for AnalyzeSystemProcess {
    fn connection_id(&self) -> u64 {
        self.id
    }

    fn process_info(&self) -> Option<ProcessInfo> {
        Some(ProcessInfo {
            id: self.id,
            user: "auto_analyze".to_owned(),
            database: String::new(),
            command: "Query".to_owned(),
            sql: self.sql.clone(),
        })
    }

    fn kill(&self) {
        self.killer.SendKillSignal(QueryInterrupted);
    }
}

struct AnalyzeProcessGuard {
    domain: Arc<Domain>,
    id: u64,
}

impl AnalyzeProcessGuard {
    fn new(domain: Arc<Domain>, session: &ConcreteSession, sql: &str) -> Result<Self, String> {
        let id = domain.next_connection_id();
        GLOBAL_AUTO_ANALYZE_PROCESS_LIST.track(id);
        let process = Arc::new(AnalyzeSystemProcess {
            id,
            sql: sql.to_owned(),
            killer: session.SQLKiller(),
        });
        if let Err(error) = domain.sys_processes().track(id, process) {
            GLOBAL_AUTO_ANALYZE_PROCESS_LIST.untrack(id);
            domain.release_connection_id(id);
            return Err(error.to_string());
        }
        Ok(Self { domain, id })
    }
}

impl Drop for AnalyzeProcessGuard {
    fn drop(&mut self) {
        GLOBAL_AUTO_ANALYZE_PROCESS_LIST.untrack(self.id);
        self.domain.sys_processes().untrack(self.id);
        self.domain.release_connection_id(self.id);
    }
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

    fn mlog_analyze_stopped(&self, cancel: &Cancellation) -> bool {
        cancel.is_canceled()
            || !astersql_sessionctx_vardef::RunAutoAnalyze.Load()
            || self
                .domain
                .upgrade()
                .is_none_or(|domain| domain.is_closed())
    }

    fn can_analyze_mlog(&self, cancel: &Cancellation) -> bool {
        if self.mlog_analyze_stopped(cancel) {
            return false;
        }
        let Ok(domain) = self.domain() else {
            return false;
        };
        let mut parameters = HashMap::new();
        for name in [TIDB_AUTO_ANALYZE_START_TIME, TIDB_AUTO_ANALYZE_END_TIME] {
            if let Some(value) = domain.global_system_variable(name) {
                parameters.insert(name.to_owned(), value);
            }
        }
        CheckAutoAnalyzeWindow(&parameters).2 && !self.mlog_analyze_stopped(cancel)
    }

    fn mlog_auto_analyze_ratio(&self) -> Result<f64, String> {
        let domain = self.domain()?;
        let value = domain
            .global_system_variable(astersql_sessionctx_vardef::TiDBMLogAutoAnalyzeRatio)
            .unwrap_or_else(|| astersql_sessionctx_vardef::DefMLogAutoAnalyzeRatio.to_string());
        match value.parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(value.max(0.0)),
            _ => {
                super::BgLogger().log(
                    super::LogLevel::Warn,
                    "failed to parse mlog auto analyze ratio, using default",
                    [super::LogField::String("value".into(), value)],
                );
                Ok(astersql_sessionctx_vardef::DefMLogAutoAnalyzeRatio)
            }
        }
    }

    fn resolve_mlog_identity(
        session: &ConcreteSession,
        id: i64,
    ) -> SessionResult<Option<(String, String)>> {
        let schema = session.domain().info_schema();
        let Some(table) = schema.TableByID(id) else {
            return Ok(None);
        };
        let model = table
            .ModelMeta()
            .map_err(|error| SessionError::new(error.to_string()))?;
        if model.MaterializedViewLog.is_none() {
            return Ok(None);
        }
        let Some(database) = astersql_infoschema::SchemaByTable(schema.as_ref(), table.Meta())
        else {
            return Ok(None);
        };
        if database.name.lower.is_empty() || table.Meta().name.lower.is_empty() {
            return Ok(None);
        }
        Ok(Some((
            database.name.lower.clone(),
            table.Meta().name.lower.clone(),
        )))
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
        self.with_session(ctx, |session| {
            let rows = mview_refresh::rows(
                session,
                "SELECT i.MVIEW_ID, i.NEXT_REFRESH_UNIX_SECONDS, i.LAST_SUCCESS_READ_TSO,
                        a.ALERT_LEVEL, a.LAST_SUCCESS_SNAPSHOT_TIME
                 FROM mysql.tidb_mview_refresh_info AS i
                 LEFT JOIN mysql.tidb_mview_refresh_alert AS a ON a.MVIEW_ID=i.MVIEW_ID
                 WHERE i.NEXT_REFRESH_UNIX_SECONDS IS NOT NULL",
            )?;
            let schema = session.domain().info_schema();
            let mut tasks = BTreeMap::new();
            for row in rows {
                let [id, next, tso, persisted_level, persisted_snapshot] = row.as_slice() else {
                    return Err(SessionError::new("invalid MV refresh metadata row"));
                };
                let (Some(id), Some(next)) =
                    (optional_number::<i64>(id)?, optional_number::<i64>(next)?)
                else {
                    continue;
                };
                if id <= 0 {
                    continue;
                }
                let tso = optional_number::<u64>(tso)?.unwrap_or_default();
                let last_success_time = (tso > 0).then(|| unix_milli(extract_physical(tso)));
                let identity = schema.TableByID(id).and_then(|table| {
                    let meta = table.ModelMeta().ok()?;
                    let db = astersql_infoschema::SchemaByTable(schema.as_ref(), table.Meta())?;
                    if db.name.lower.is_empty() || table.Meta().name.lower.is_empty() {
                        return None;
                    }
                    let (warning_seconds, overdue_seconds) = meta
                        .MaterializedView
                        .as_ref()
                        .map(|mv| (mv.AlertWarningSec.max(0), mv.AlertOverdueSec.max(0)))
                        .unwrap_or_default();
                    Some(RefreshAlertIdentity {
                        schema_name: db.name.lower.clone(),
                        view_name: table.Meta().name.lower.clone(),
                        warning_seconds,
                        overdue_seconds,
                    })
                });
                tasks.insert(
                    id,
                    MViewTask::new(id, unix(next, 0))
                        .with_refresh_alert_metadata(identity, tso, last_success_time)
                        .with_persisted_refresh_alert_state(
                            optional_text(persisted_level).map(str::to_owned),
                            persisted_alert_snapshot_matches(persisted_snapshot, last_success_time),
                        ),
                );
            }
            Ok(tasks)
        })
    }

    fn sync_mv_refresh_alert_states(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        updated_at: Timestamp,
        states: &[RefreshAlertState],
    ) -> Result<(), String> {
        if states.is_empty() {
            return Ok(());
        }
        self.with_session(ctx, |session| {
            let updated_at = timestamp_literal(updated_at)?;
            let (alerted, resolved): (Vec<_>, Vec<_>) = states.iter().filter(|state| state.view_id > 0)
                .partition(|state| state.level.is_some());
            for batch in resolved.chunks(REFRESH_ALERT_BATCH_SIZE) {
                let ids = batch.iter().map(|state| state.view_id.to_string()).collect::<Vec<_>>().join(",");
                mview_refresh::sql(session, &format!(
                    "DELETE FROM mysql.tidb_mview_refresh_alert WHERE MVIEW_ID IN ({ids}) AND REFRESH_FAILED IS NULL"
                ))?;
                mview_refresh::sql(session, &format!(
                    "UPDATE mysql.tidb_mview_refresh_alert SET ALERT_LEVEL=NULL, UPDATE_TIME={updated_at}
                     WHERE MVIEW_ID IN ({ids}) AND REFRESH_FAILED IS NOT NULL AND ALERT_LEVEL IS NOT NULL"
                ))?;
            }
            for batch in alerted.chunks(REFRESH_ALERT_BATCH_SIZE) {
                let values = batch.iter().map(|state| {
                    let last_success = state.last_success_time.map(timestamp_literal).transpose()?
                        .unwrap_or_else(|| "NULL".to_owned());
                    Ok(format!("({},{},{},'{}',{last_success},{updated_at})",
                        state.view_id, quote_argument(&state.identity.schema_name),
                        quote_argument(&state.identity.view_name), state.level.unwrap().as_str()))
                }).collect::<SessionResult<Vec<_>>>()?.join(",");
                mview_refresh::sql(session, &format!(
                    "INSERT INTO mysql.tidb_mview_refresh_alert
                     (MVIEW_ID,MVIEW_SCHEMA,MVIEW_NAME,ALERT_LEVEL,LAST_SUCCESS_SNAPSHOT_TIME,UPDATE_TIME)
                     VALUES {values} ON DUPLICATE KEY UPDATE MVIEW_SCHEMA=VALUES(MVIEW_SCHEMA),
                     MVIEW_NAME=VALUES(MVIEW_NAME), ALERT_LEVEL=VALUES(ALERT_LEVEL),
                     LAST_SUCCESS_SNAPSHOT_TIME=VALUES(LAST_SUCCESS_SNAPSHOT_TIME), UPDATE_TIME=VALUES(UPDATE_TIME)"
                ))?;
            }
            Ok(())
        })
    }

    fn cleanup_stale_mv_refresh_alerts(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<(), String> {
        self.with_session(ctx, |session| {
            mview_refresh::sql(session,
                "UPDATE mysql.tidb_mview_refresh_alert AS a JOIN mysql.tidb_mview_refresh_info AS i ON a.MVIEW_ID=i.MVIEW_ID
                 SET a.ALERT_LEVEL=NULL, a.UPDATE_TIME=NOW(6)
                 WHERE i.NEXT_REFRESH_UNIX_SECONDS IS NULL AND a.ALERT_LEVEL IS NOT NULL")?;
            mview_refresh::sql(session,
                "DELETE a FROM mysql.tidb_mview_refresh_alert AS a LEFT JOIN mysql.tidb_mview_refresh_info AS i ON a.MVIEW_ID=i.MVIEW_ID
                 WHERE i.MVIEW_ID IS NULL OR (a.ALERT_LEVEL IS NULL AND a.REFRESH_FAILED IS NULL)")
        })
    }

    fn load_all_tidb_mv_log_accumulation_tasks(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogAccumulationTask>, String> {
        self.with_session(ctx, |session| {
            let schema = session.domain().info_schema();
            let mut tasks = BTreeMap::new();
            for row in
                mview_refresh::rows(session, "SELECT MLOG_ID FROM mysql.tidb_mlog_purge_info")?
            {
                let [id] = row.as_slice() else {
                    return Err(SessionError::new("invalid MV log metadata row"));
                };
                let Some(id) = optional_number::<i64>(id)?.filter(|id| *id > 0) else {
                    continue;
                };
                let Some(table) = schema.TableByID(id) else {
                    continue;
                };
                let model = table
                    .ModelMeta()
                    .map_err(|error| SessionError::new(error.to_string()))?;
                let Some(log) = &model.MaterializedViewLog else {
                    continue;
                };
                let (alert_rows, enabled) = log.EffectiveLogAccumulationAlertRows();
                if !enabled {
                    continue;
                }
                let Some(db) = astersql_infoschema::SchemaByTable(schema.as_ref(), table.Meta())
                else {
                    continue;
                };
                if db.name.lower.is_empty() || table.Meta().name.lower.is_empty() {
                    continue;
                }
                tasks.insert(
                    id,
                    MLogAccumulationTask {
                        schema_name: db.name.lower.clone(),
                        log_name: table.Meta().name.lower.clone(),
                        alert_rows,
                    },
                );
            }
            Ok(tasks)
        })
    }

    fn load_tidb_mv_log_accumulation_row_counts(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        tasks: &BTreeMap<i64, MLogAccumulationTask>,
    ) -> Result<BTreeMap<i64, u64>, String> {
        if tasks.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.with_session(ctx, |session| {
            // The restricted session belongs to this scan and is discarded afterwards.
            mview_refresh::sql(session, "SET tidb_distsql_scan_concurrency=1")?;
            let mut counts = BTreeMap::new();
            for (&id, task) in tasks {
                if ctx.is_canceled() {
                    return Err(SessionError::new(
                        "materialized view maintenance has stopped",
                    ));
                }
                let target = format!(
                    "{}.{}",
                    mview_refresh::ident(&task.schema_name),
                    mview_refresh::ident(&task.log_name)
                );
                let rows = match mview_refresh::rows(
                    session,
                    &format!(
                        "SELECT /*+ read_from_storage(tiflash[{target}]) */ COUNT(*) FROM {target}"
                    ),
                ) {
                    Ok(rows) => rows,
                    Err(_) if session.domain().info_schema().TableByID(id).is_none() => continue,
                    Err(error) => return Err(error),
                };
                let Some([count]) = rows.first().filter(|_| rows.len() == 1).map(Vec::as_slice)
                else {
                    return Err(SessionError::new(
                        "unexpected COUNT(*) result shape for MV log accumulation",
                    ));
                };
                let count = optional_number::<u64>(count)?.ok_or_else(|| {
                    SessionError::new("unexpected NULL COUNT(*) for MV log accumulation")
                })?;
                counts.insert(id, count);
            }
            Ok(counts)
        })
    }

    fn load_all_tidb_mv_log_analyze_tasks(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
    ) -> Result<BTreeMap<i64, MLogAnalyzeTask>, String> {
        if !self.can_analyze_mlog(ctx) {
            return Ok(BTreeMap::new());
        }
        let ratio = self.mlog_auto_analyze_ratio()?;
        self.with_session(ctx, |session| {
            if !self.can_analyze_mlog(ctx) {
                return Ok(BTreeMap::new());
            }
            let locked =
                mview_refresh::rows(session, "SELECT table_id FROM mysql.stats_table_locked")?
                    .into_iter()
                    .filter_map(|row| {
                        row.first()
                            .and_then(|id| optional_number::<i64>(id).ok())
                            .flatten()
                    })
                    .collect::<std::collections::BTreeSet<_>>();
            let rows =
                mview_refresh::rows(session, "SELECT MLOG_ID FROM mysql.tidb_mlog_purge_info")?;
            let domain = session.domain();
            let handle = domain.stats_handle();
            let handle = handle
                .lock()
                .map_err(|error| SessionError::new(error.to_string()))?;
            let mut tasks = BTreeMap::new();
            for row in rows {
                let [id] = row.as_slice() else {
                    return Err(SessionError::new("invalid MV log metadata row"));
                };
                let Some(id) = optional_number::<i64>(id)?.filter(|id| *id > 0) else {
                    continue;
                };
                if locked.contains(&id) {
                    continue;
                }
                let Some((schema_name, log_name)) = Self::resolve_mlog_identity(session, id)?
                else {
                    continue;
                };
                let (needed, reason) =
                    need_analyze_mlog(handle.non_pseudo_physical_table_stats(id), ratio);
                if needed {
                    tasks.insert(
                        id,
                        MLogAnalyzeTask {
                            schema_name,
                            log_name,
                            reason,
                            ratio,
                        },
                    );
                }
            }
            Ok(tasks)
        })
    }

    fn analyze_mv_log(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        id: i64,
    ) -> Result<(), String> {
        if self.mlog_analyze_stopped(ctx) {
            return Ok(());
        }
        self.with_session(ctx, |session| {
            let Some((schema_name, log_name)) = Self::resolve_mlog_identity(session, id)? else {
                return Ok(());
            };
            let locked = mview_refresh::rows(
                session,
                &format!("SELECT table_id FROM mysql.stats_table_locked WHERE table_id={id}"),
            )?;
            if !locked.is_empty() {
                return Ok(());
            }
            let ratio = self.mlog_auto_analyze_ratio().map_err(SessionError::new)?;
            let domain = session.domain();
            let stats = domain
                .stats_handle()
                .lock()
                .map_err(|error| SessionError::new(error.to_string()))?
                .non_pseudo_physical_table_stats(id)
                .cloned();
            if !need_analyze_mlog(stats.as_ref(), ratio).0 || !self.can_analyze_mlog(ctx) {
                return Ok(());
            }
            let sql = format!(
                "ANALYZE TABLE {}.{}",
                mview_refresh::ident(&schema_name),
                mview_refresh::ident(&log_name)
            );
            let _process = AnalyzeProcessGuard::new(domain.clone(), session, &sql)
                .map_err(SessionError::new)?;
            mview_refresh::sql(session, &sql)
        })
    }

    fn current_tso(&self, ctx: &Cancellation, _: &dyn SessionPool) -> Result<u64, String> {
        if ctx.is_canceled() {
            return Err("materialized view maintenance has stopped".to_owned());
        }
        let tso = self
            .domain()?
            .storage()
            .with_storage(|store| store.CurrentVersion("global"))
            .map_err(|error| error.to_string())?
            .Ver;
        if tso == 0 {
            return Err("get current tso failed: invalid version".to_owned());
        }
        Ok(tso)
    }

    fn purge_mv_history_before_tso(
        &self,
        ctx: &Cancellation,
        _: &dyn SessionPool,
        current_tso: u64,
        refresh_retention: Duration,
        purge_retention: Duration,
    ) -> Result<(), String> {
        self.with_session(ctx, |session| {
            let heartbeat = timestamp_literal(unix_milli(cutoff_millis(
                current_tso,
                HISTORY_HEARTBEAT_TIMEOUT,
            )))?;
            let mut failures = Vec::new();
            for (history, retention) in [
                (&REFRESH_HISTORY, refresh_retention),
                (&PURGE_HISTORY, purge_retention),
            ] {
                let cutoff = if retention.is_zero() {
                    current_tso
                } else {
                    (cutoff_millis(current_tso, retention) as u64) << TSO_LOGICAL_BITS
                };
                let reconciled =
                    execute_history_batches(ctx, session, &history.reconcile_statement(&heartbeat));
                let expired = execute_history_batches(
                    ctx,
                    session,
                    &history.delete_statement(&format!("< {cutoff}"), HISTORY_BATCH_SIZE),
                );
                let capped =
                    history.purge_by_count(ctx, session, DEFAULT_MV_HISTORY_GC_MAX_RECORDS);
                for (operation, result) in [
                    ("reconcile stale running rows", reconciled),
                    ("purge expired rows", expired),
                    ("cap history rows", capped),
                ] {
                    if let Err(error) = result {
                        failures.push(format!("{} {operation}: {error}", history.table));
                    }
                }
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(SessionError::new(failures.join("; ")))
            }
        })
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
