// Copyright 2026 AsterSQL.

use super::*;
use std::sync::{Arc, LazyLock, Mutex, Weak};

type SchemaKey = (u64, String);
#[derive(Default)]
struct Activity {
    transition: Weak<Mutex<()>>,
    writers: Vec<(u64, Weak<()>)>,
}

static ACTIVITY: LazyLock<Mutex<HashMap<SchemaKey, Activity>>> = LazyLock::new(Default::default);

impl ConcreteSession {
    pub(super) fn schema_is_read_only(&self, name: &str) -> bool {
        self.domain
            .info_schema()
            .SchemaByName(&astersql_infoschema::CiString::new(name))
            .is_some_and(|db| db.read_only)
    }

    // Register before consulting the latest snapshot. Publication either sees
    // the registration or the writer sees the new flag. An explicit transaction
    // holds its registration until commit/rollback (including commit retries).
    pub(super) fn register_schema_write(&self, name: &str) -> SessionResult<Arc<()>> {
        let name = name.to_ascii_lowercase();
        let ts = self
            .state
            .borrow()
            .transaction
            .as_ref()
            .map_or(0, |txn| txn.StartTS());
        let key = (runtime_domain_id(&self.domain), name.clone());
        let token = Arc::new(());
        {
            let mut activity = ACTIVITY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let writers = &mut activity.entry(key).or_default().writers;
            writers.retain(|(_, writer)| writer.strong_count() > 0);
            writers.push((ts, Arc::downgrade(&token)));
        }
        if self.schema_is_read_only(&name) && !self.can_bypass_restricted_read_only(false) {
            return Err(SessionError::new(format!(
                "[schema:3989]Schema '{name}' is in read only mode."
            )));
        }
        if ts != 0 {
            self.state
                .borrow_mut()
                .schema_write_tokens
                .entry(name)
                .or_insert_with(|| token.clone());
        }
        Ok(token)
    }

    pub(super) fn check_schema_writes(
        &self,
        statement: &dyn ast::Node,
    ) -> SessionResult<Vec<Arc<()>>> {
        if self.sql_dialect() != ast::SqlDialect::MySQL {
            return Ok(Vec::new());
        }
        let current = if statement.as_any().is::<ast::AlterDatabaseStmt>() {
            self.state.borrow().current_database.clone()
        } else {
            self.current_database()
        };
        let promote = self.state.borrow().enable_shared_lock_promotion;
        let names = astersql_planner_core::preprocess::schema_write_targets(
            statement,
            &current,
            promote,
            |db, table, column| {
                self.resolve_runtime_table(db, table)
                    .is_some_and(|t| t.Columns.iter().any(|c| c.Name.L == column))
            },
        );
        // Physical ingestion is authorized at entry. It can outlive a later
        // transition and must not participate in the transaction drain.
        if statement.as_any().is::<ast::ImportIntoStmt>() {
            for name in names {
                if self.schema_is_read_only(&name) && !self.can_bypass_restricted_read_only(false) {
                    return Err(SessionError::new(format!(
                        "[schema:3989]Schema '{name}' is in read only mode."
                    )));
                }
            }
            return Ok(Vec::new());
        }
        names
            .iter()
            .map(|name| self.register_schema_write(name))
            .collect()
    }

    pub(super) fn wait_schema_transactions(
        &self,
        database: &str,
        exclude: u64,
    ) -> Result<(), String> {
        let key = (
            runtime_domain_id(&self.domain),
            database.to_ascii_lowercase(),
        );
        match astersql_domain_infosync::GetAllServerInfo() {
            Ok(nodes) if nodes.is_empty() => {
                return Err("incomplete transaction scan for database read-only transition".into());
            }
            Ok(nodes) if nodes.len() > 1 => self.drain_cluster_writers(database, exclude)?,
            Err(astersql_domain_infosync::Error::NotInitialized) | Ok(_) => {}
            Err(error) => return Err(error.to_string()),
        }
        let mut pending = ACTIVITY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .map(|activity| activity.writers.clone())
            .unwrap_or_default();
        loop {
            pending
                .retain(|(ts, writer)| (*ts == 0 || *ts != exclude) && writer.strong_count() != 0);
            if pending.is_empty() {
                return Ok(());
            }
            if self.sql_killer.GetKillSignal() > 0 {
                return Err("context canceled".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }

    fn drain_cluster_writers(&self, database: &str, exclude: u64) -> Result<(), String> {
        let reader = ConcreteSession::new(self.domain.clone());
        reader.SetInRestrictedSQL(true);
        let scan = |sql: &str| -> Result<Vec<Vec<String>>, String> {
            let mut sets = reader.execute(sql).map_err(|e| e.to_string())?;
            if sets.len() != 1 {
                return Err("missing cluster transaction result".into());
            }
            let mut rows = Vec::new();
            while let Some(row) = sets[0].next_row().map_err(|e| e.to_string())? {
                rows.push(row);
            }
            sets[0].close().map_err(|e| e.to_string())?;
            if !reader.session_vars.StmtCtx.GetWarnings().is_empty()
                || !reader.state.borrow().current_warnings.is_empty()
            {
                return Err("incomplete transaction scan for database read-only transition".into());
            }
            Ok(rows)
        };
        let cutoff = reader.current_store_ts().map_err(|e| e.to_string())?;
        let tables = self
            .domain
            .info_schema()
            .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|t| t.id)
            .collect::<HashSet<_>>();
        let mut pending = BTreeSet::new();
        for row in scan(&format!(
            "SELECT RELATED_TABLE_IDS, ID FROM INFORMATION_SCHEMA.CLUSTER_TIDB_TRX WHERE ID != {exclude} AND ID < {cutoff}"
        ))? {
            let [ids, ts] = row.as_slice() else {
                return Err("invalid cluster transaction row".into());
            };
            for id in ids.split(',').filter(|s| !s.is_empty()) {
                if tables.contains(&id.parse::<i64>().map_err(|e| e.to_string())?) {
                    pending.insert(ts.parse::<u64>().map_err(|e| e.to_string())?);
                    break;
                }
            }
        }
        while !pending.is_empty() {
            if self.sql_killer.GetKillSignal() > 0 {
                return Err("context canceled".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            let ids = pending
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let mut active = HashSet::new();
            for row in scan(&format!(
                "SELECT ID FROM INFORMATION_SCHEMA.CLUSTER_TIDB_TRX WHERE ID IN ({ids})"
            ))? {
                let [id] = row.as_slice() else {
                    return Err("invalid transaction ID row".into());
                };
                active.insert(id.parse::<u64>().map_err(|e| e.to_string())?);
            }
            pending.retain(|id| active.contains(id));
        }
        Ok(())
    }

    pub(super) fn alter_schema_read_only(
        &self,
        database: &str,
        enabled: bool,
    ) -> SessionResult<()> {
        if astersql_meta_metadef::IsMemOrSysDB(database) {
            return Err(SessionError::new(format!(
                "[ddl:3552]Access to system schema '{database}' is rejected."
            )));
        }
        if let (Some(user), Some(host)) = (
            self.login_user.as_deref(),
            self.authenticated_host.as_deref(),
        ) && !runtime_privilege_handle(&self.domain)
            .Get()
            .RequestVerification(
                &self.active_roles.borrow(),
                user,
                host,
                database,
                "",
                "",
                astersql_privilege_privileges::AlterPriv,
            )
        {
            return Err(SessionError::new(format!(
                "[planner:1044]Access denied for user '{user}'@'{host}' to database '{database}'"
            )));
        }
        if enabled {
            astersql_ddl::schema::check_schema_read_only_compatibility()
                .map_err(SessionError::new)?;
        }
        let db = self
            .domain
            .info_schema()
            .SchemaByName(&astersql_infoschema::CiString::new(database))
            .ok_or_else(|| {
                SessionError::new(format!("[schema:1049]Unknown database '{database}'"))
            })?;
        let start = self.state.borrow().statement_txn_start_ts;
        if self.persistent_actions_enabled() {
            use astersql_meta_model::group_3::*;
            let mut job = Job {
                tp: ACTION_MODIFY_SCHEMA_READ_ONLY,
                schema_id: db.id,
                schema_name: database.to_owned(),
                version: JobVersion::V2,
                query: self.state.borrow().last_query_string.clone(),
                raw_args: serde_json::to_vec(
                    &serde_json::json!({"read_only":enabled,"ddl_start_ts":start}),
                )
                .map_err(|e| SessionError::new(e.to_string()))?,
                ..Default::default()
            };
            self.domain
                .ddl()
                .ok_or_else(|| SessionError::new("DDL service unavailable"))?
                .submit_persistent_job(&mut job)
                .map_err(SessionError::new)?;
            self.domain
                .reload()
                .map_err(|e| SessionError::new(e.to_string()))?;
            return self.update_self_version_with_retry();
        }

        // Embedded domains use canonical metadata transactions without an owner.
        // Serialize even no-ops until the preceding transition has drained.
        let key = (runtime_domain_id(&self.domain), database.to_owned());
        let transition = {
            let mut activity = ACTIVITY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let slot = &mut activity.entry(key).or_default().transition;
            slot.upgrade().unwrap_or_else(|| {
                let lock = Arc::new(Mutex::new(()));
                *slot = Arc::downgrade(&lock);
                lock
            })
        };
        let _lock = transition
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let publish = |value| {
            self.domain
                .ddl_modify_schema_read_only(database, value)
                .map_err(|e| session_error("publish database read only", e))
        };
        if publish(enabled)?
            && enabled
            && let Err(error) = self.wait_schema_transactions(database, start)
        {
            publish(false)?;
            return Err(SessionError::new(error));
        }
        Ok(())
    }
}
