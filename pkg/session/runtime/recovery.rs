// Copyright 2026 AsterSQL.
// Copyright 2015 PingCAP, Inc.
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

//! RECOVER/FLASHBACK TABLE and FLASHBACK DATABASE execution.

use super::*;
use astersql_ddl::table::RecoverGCBarrier;

fn remove_recover_ranges(
    writer: &ConcreteSession,
    drop_id: i64,
    must_rollback: &mut bool,
) -> SessionResult<()> {
    astersql_ddl::delete_range::remove_from_gc_delete_range_with_session(
        drop_id,
        must_rollback,
        |query| mview_refresh::sql(writer, query).map_err(|e| e.to_string()),
    )
    .map_err(SessionError::new)
}

impl ConcreteSession {
    fn runtime_recovery_foreign_key_tables(
        &self,
    ) -> SessionResult<Vec<(String, Arc<astersql_meta_model::TableInfo>)>> {
        let info_schema = self.domain.info_schema();
        let mut current = Vec::new();
        for database in info_schema.AllSchemas() {
            let tables = info_schema
                .SchemaTableInfos(&database.name)
                .map_err(|error| session_error("read current foreign-key metadata", error))?;
            for table in tables {
                let model = table.model_meta.clone().unwrap_or_else(|| {
                    Arc::new(astersql_meta_model::TableInfo {
                        Name: astersql_meta_model::ast::NewCIStr(&table.name.original),
                        ForeignKeys: table
                            .foreign_keys
                            .iter()
                            .map(|foreign_key| astersql_meta_model::FKInfo {
                                Name: astersql_meta_model::ast::NewCIStr(
                                    &foreign_key.name.original,
                                ),
                                RefSchema: astersql_meta_model::ast::NewCIStr(
                                    &foreign_key.ref_schema.original,
                                ),
                                RefTable: astersql_meta_model::ast::NewCIStr(
                                    &foreign_key.ref_table.original,
                                ),
                                Version: astersql_meta_model::FKVersion1,
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    })
                });
                current.push((database.name.lower.clone(), model));
            }
        }
        Ok(current)
    }

    fn prepare_runtime_recovery_table(
        &self,
        database: &str,
        table: &astersql_meta_model::TableInfo,
        new_name: Option<&str>,
    ) -> SessionResult<astersql_meta_model::TableInfo> {
        let destination = new_name
            .filter(|name| !name.is_empty())
            .unwrap_or(&table.Name.L);
        if self.domain.stats_table(database, destination).is_some() {
            return Err(SessionError::new(format!(
                "[schema:1050]Table '{}' already exists",
                destination
            )));
        }
        let current = self.runtime_recovery_foreign_key_tables()?;
        astersql_executor::ddl::prepare_flashback_table_foreign_keys(
            current
                .iter()
                .map(|(schema, table)| (schema.as_str(), table.as_ref())),
            database,
            table,
            new_name,
        )
        .map_err(|error| {
            let error = astersql_util_dbterror::ErrGeneralUnsupportedDDL
                .GenWithStackByArgs(&[error.to_string().into()]);
            SessionError::with_source(error.to_string(), error)
        })
    }

    fn runtime_gc_safe_point(&self) -> SessionResult<u64> {
        let rows = self
            .domain
            .restricted_stats_query(
                "SELECT HIGH_PRIORITY variable_value FROM mysql.tidb WHERE variable_name='tikv_gc_safe_point'",
                &[],
            )
            .map_err(|error| session_error("read GC safe point", error))?;
        if rows.len() != 1 || rows[0].len() != 1 {
            return Err(SessionError::new("can not get 'tikv_gc_safe_point'"));
        }
        let value = &rows[0][0];
        let without_zone_name = value
            .rsplit_once(' ')
            .map_or(value.as_str(), |(prefix, _)| prefix);
        let timestamp = chrono::DateTime::parse_from_str(without_zone_name, "%Y%m%d-%H:%M:%S %z")
            .or_else(|_| {
                chrono::DateTime::parse_from_str(without_zone_name, "%Y%m%d-%H:%M:%S%.f %z")
            })
            .map_err(|_| SessionError::new(format!("invalid GC safe point {value:?}")))?;
        let physical = u64::try_from(timestamp.timestamp_millis())
            .map_err(|_| SessionError::new("GC safe point predates the Unix epoch"))?;
        Ok(physical << 18)
    }

    fn runtime_recovery_job(
        &self,
        job_id: Option<i64>,
        database: &str,
        table: Option<&str>,
        kinds: &[&str],
    ) -> SessionResult<RuntimeDdlJob> {
        let domain_id = Arc::as_ptr(&self.domain) as usize;
        RUNTIME_DDL_JOBS
            .lock()
            .expect("runtime DDL jobs lock poisoned")
            .history
            .iter()
            .rev()
            .find(|job| {
                job.domain_id == domain_id
                    && job.state == "synced"
                    && job_id.is_none_or(|id| job.id == id)
                    && kinds.iter().any(|kind| job.kind == *kind)
                    && job.database.eq_ignore_ascii_case(database)
                    && table.is_none_or(|table| {
                        job.old_tables
                            .iter()
                            .any(|(_, info)| info.Name.L.eq_ignore_ascii_case(table))
                    })
            })
            .cloned()
            .ok_or_else(|| {
                SessionError::new(job_id.map_or_else(
                    || "can't find dropped table in DDL history".to_owned(),
                    |id| format!("DDL job {id} is not a recoverable table job"),
                ))
            })
    }

    fn validate_recovery_safe_point(&self, job: &RuntimeDdlJob) -> SessionResult<()> {
        let safe_point = self.runtime_gc_safe_point()?;
        if safe_point > job.real_start_ts {
            return Err(SessionError::new(format!(
                "snapshot is older than GC safe point {safe_point}"
            )));
        }
        Ok(())
    }

    fn with_recover_gc<T>(
        &self,
        id: i64,
        ts: u64,
        work: impl FnOnce(&RecoverGCBarrier) -> SessionResult<T>,
    ) -> SessionResult<T> {
        let cancel = || {
            if let Some(job) = RUNTIME_DDL_JOBS
                .lock()
                .expect("runtime DDL jobs lock poisoned")
                .active
                .get_mut(&id)
            {
                job.cancelled = true;
            }
        };
        let pd = self
            .domain
            .storage()
            .with_storage(|store| store.DDLRecoverGCClient())
            .map_err(|e| {
                cancel();
                session_error("resolve recovery PD client", e)
            })?;
        astersql_ddl::job_worker::run_recover_job(
            RecoverGCBarrier::new(pd, id),
            ts,
            cancel,
            SessionError::new,
            |barrier| {
                let safe_point = self.runtime_gc_safe_point()?;
                if safe_point > ts {
                    cancel();
                    return Err(SessionError::new(format!(
                        "snapshot is older than GC safe point {safe_point}"
                    )));
                }
                barrier.check().map_err(SessionError::new)?;
                work(barrier)
            },
        )
    }

    fn recover_policy_rows(
        &self,
        database: &str,
        table: &astersql_meta_model::TableInfo,
        ts: u64,
        must_rollback: &mut bool,
    ) -> SessionResult<()> {
        let schema = self
            .domain
            .historical_info_schema(ts)
            .map_err(|e| SessionError::new(e.to_string()))?;
        if self
            .snapshot_table(&schema, "mysql", "tidb_masking_policy")
            .is_none()
        {
            return Ok(());
        }
        let pool = super::system_session::SystemSessionPool::new(self.domain.clone());
        let sql = format!(
            "{} WHERE table_id={} ORDER BY policy_id",
            astersql_meta::masking::SELECT_SQL,
            table.ID
        );
        let rows = pool
            .acquire()
            .map_err(SessionError::new)?
            .read_masking_snapshot(ts, sql)
            .map_err(SessionError::new)?;
        for row in rows {
            let insert = astersql_ddl::persistent_masking_actions::recovered_policy_insert(
                &row, database, table,
            )
            .map_err(SessionError::new)?;
            *must_rollback = true;
            super::mview_refresh::sql(self, &insert)?;
            if astersql_testkit_testfailpoint::eval_bool(
                "github.com/pingcap/tidb/pkg/ddl/mockRestoreMaskingPolicyError",
            ) {
                return Err(SessionError::new("mock masking policy recovery error"));
            }
        }
        Ok(())
    }

    fn restore_runtime_table(
        &self,
        database: &str,
        table: astersql_meta_model::TableInfo,
        new_name: Option<&str>,
        drop_id: i64,
        snapshot_ts: u64,
        barrier: &RecoverGCBarrier,
    ) -> SessionResult<astersql_meta_model::TableInfo> {
        // Recheck immediately before metadata persistence. This is the owner-side
        // guard for foreign-key DDLs that race the frontend admission check.
        let mut table = self.prepare_runtime_recovery_table(database, &table, new_name)?;
        // Go disables TTL scheduling on recovered/flashback tables so no
        // expiration job can run before the operator inspects the restored
        // data and explicitly re-enables TTL.
        if let Some(ttl) = table.TTLInfo.as_mut() {
            ttl.Enable = false;
        }
        if self.domain.stats_table(database, &table.Name.L).is_some() {
            return Err(SessionError::new(format!(
                "[schema:1050]Table '{}' already exists",
                table.Name.O
            )));
        }
        use super::mview_refresh::sql;
        let writer = ConcreteSession::new(self.domain.clone());
        writer.state.borrow_mut().in_restricted_sql = true;
        let lock = self.domain.lock_transactional_ddl();
        sql(&writer, "BEGIN OPTIMISTIC")?;
        let mut must_rollback = false;
        let attempt = (|| {
            barrier.check().map_err(SessionError::new)?;
            remove_recover_ranges(&writer, drop_id, &mut must_rollback)?;
            writer.recover_policy_rows(database, &table, snapshot_ts, &mut must_rollback)?;
            let change = {
                let mut state = writer.state.borrow_mut();
                let txn = state
                    .transaction
                    .as_mut()
                    .ok_or_else(|| SessionError::new("missing RECOVER TABLE transaction"))?;
                astersql_domain::DdlMetadataService::recover_table_in_transaction(
                    txn.as_mut(),
                    database,
                    table,
                )
                .map_err(|e| session_error("persist recovered table metadata", e))?
            };
            barrier.check().map_err(SessionError::new)?;
            writer.commit_ddl_transaction()?;
            Ok(change)
        })();
        drop(lock);
        let change = match attempt {
            Ok(change) => change,
            Err(e) => {
                sql(&writer, "ROLLBACK")?;
                if must_rollback {
                    astersql_testkit_testfailpoint::inject_value(
                        "github.com/pingcap/tidb/pkg/ddl/afterRollbackTxnForMustRollbackTxnOnError",
                        database,
                    );
                }
                return Err(e);
            }
        };
        self.domain
            .publish_recovered_database(change)
            .map_err(|e| session_error("publish RECOVER TABLE", e))?
            .new_tables
            .into_iter()
            .next()
            .map(|(_, t)| t)
            .ok_or_else(|| SessionError::new("RECOVER TABLE produced no metadata"))
    }

    fn execute_runtime_table_recovery(
        &self,
        job: RuntimeDdlJob,
        table_name: Option<&str>,
        new_name: Option<&str>,
        for_flashback: bool,
    ) -> SessionResult<()> {
        self.validate_recovery_safe_point(&job)?;
        let (database, table) = job
            .old_tables
            .iter()
            .find(|(_, info)| table_name.is_none_or(|name| info.Name.L.eq_ignore_ascii_case(name)))
            .cloned()
            .ok_or_else(|| SessionError::new("recoverable table metadata is missing"))?;
        if for_flashback {
            astersql_executor::ddl::check_flashback_table_materialized_view(&table)
                .map_err(SessionError::new)?;
        }
        // Frontend guard: reject before a recovery job is visible to the owner.
        let _ = self.prepare_runtime_recovery_table(&database, &table, new_name)?;
        astersql_testkit_testfailpoint::inject_value(
            "github.com/pingcap/tidb/pkg/ddl/afterCheckRecoverTableForeignKeys",
            &table.ID.to_string(),
        );
        let recovery_id = begin_runtime_ddl_job(
            &self.domain,
            &database,
            new_name.unwrap_or(&table.Name.L),
            "recover table",
        );
        let guard = RuntimeDdlJobGuard::new(recovery_id);
        astersql_testkit_testfailpoint::inject_value(
            "github.com/pingcap/tidb/pkg/ddl/beforeRunOneJobStep",
            "recover table",
        );
        // Go retries the first injected commit failure. The compact metadata
        // transaction is only attempted after that synthetic failed attempt.
        if astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/ddl/mockRecoverTableCommitErr",
        ) && astersql_testkit_testfailpoint::eval_bool("tikvclient/mockCommitError")
        {
            update_runtime_ddl_detail(recovery_id, "retrying recover table commit");
        }
        let result = self
            .with_recover_gc(recovery_id, job.real_start_ts, |barrier| {
                self.restore_runtime_table(
                    &database,
                    table,
                    new_name,
                    job.id,
                    job.real_start_ts,
                    barrier,
                )
            })
            .and_then(|restored| {
                attach_runtime_ddl_table_info(recovery_id, restored);
                self.update_self_version_with_retry()
            });
        guard.finish(&result);
        result
    }

    pub(super) fn execute_recover_table(
        &self,
        statement: &ast::RecoverTableStmt,
    ) -> SessionResult<()> {
        let current_database = self.current_database();
        let (database, table_name) = statement.Table.as_ref().map_or_else(
            || (current_database.clone(), None),
            |table| {
                (
                    if table.Schema.L.is_empty() {
                        current_database.clone()
                    } else {
                        table.Schema.L.clone()
                    },
                    Some(table.Name.L.clone()),
                )
            },
        );
        let job = if statement.JobID > 0 {
            // A job ID uniquely determines its database, so locate it first.
            let domain_id = Arc::as_ptr(&self.domain) as usize;
            RUNTIME_DDL_JOBS
                .lock()
                .expect("runtime DDL jobs lock poisoned")
                .history
                .iter()
                .rev()
                .find(|job| {
                    job.domain_id == domain_id
                        && job.id == statement.JobID
                        && matches!(job.kind.as_str(), "drop table" | "truncate table")
                })
                .cloned()
                .ok_or_else(|| {
                    SessionError::new(format!(
                        "DDL job {} is not a recoverable table job",
                        statement.JobID
                    ))
                })?
        } else {
            self.runtime_recovery_job(
                None,
                &database,
                table_name.as_deref(),
                &["drop table", "truncate table"],
            )?
        };
        self.execute_runtime_table_recovery(job, table_name.as_deref(), None, false)
    }

    pub(super) fn execute_flashback_table(
        &self,
        statement: &ast::FlashBackTableStmt,
    ) -> SessionResult<()> {
        let database = if statement.Table.Schema.L.is_empty() {
            self.current_database()
        } else {
            statement.Table.Schema.L.clone()
        };
        let name = &statement.Table.Name.L;
        if let Some(current) = self.snapshot_table(&self.domain.info_schema(), &database, name) {
            astersql_executor::ddl::check_flashback_table_materialized_view(&current)
                .map_err(SessionError::new)?;
        }
        let job = self.runtime_recovery_job(
            None,
            &database,
            Some(name),
            &[
                "drop table",
                "truncate table",
                "drop materialized view",
                "drop materialized view log",
                "drop materialized view shadow table",
            ],
        )?;
        self.execute_runtime_table_recovery(
            job,
            Some(&statement.Table.Name.L),
            (!statement.NewName.is_empty()).then_some(statement.NewName.as_str()),
            true,
        )
    }

    pub(super) fn execute_flashback_database(
        &self,
        statement: &ast::FlashBackDatabaseStmt,
    ) -> SessionResult<()> {
        let source = statement.DBName.L.clone();
        let destination = if statement.NewName.is_empty() {
            source.clone()
        } else {
            statement.NewName.to_ascii_lowercase()
        };
        let job = self.runtime_recovery_job(None, &source, None, &["drop schema"])?;
        self.validate_recovery_safe_point(&job)?;
        if self
            .domain
            .ddl_database_names()
            .map_err(|error| session_error("read database metadata", error))?
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&destination))
        {
            return Err(SessionError::new(format!(
                "Can't create database '{destination}'; database exists"
            )));
        }
        let recovery_id =
            begin_runtime_ddl_job(&self.domain, &destination, "", "flashback database");
        let guard = RuntimeDdlJobGuard::new(recovery_id);
        let result = (|| {
            let change = self.restore_database_snapshot(&job, &destination, recovery_id)?;
            if let Some((_, table)) = change.new_tables.first() {
                attach_runtime_ddl_table_info(recovery_id, table.clone());
            }
            let domain_id = Arc::as_ptr(&self.domain) as usize;
            RUNTIME_DATABASES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(domain_id)
                .or_default()
                .insert(destination.clone());
            self.state
                .borrow_mut()
                .databases
                .insert(destination.clone());
            self.update_self_version_with_retry()
        })();
        guard.finish(&result);
        result
    }

    pub(super) fn check_runtime_flashback_cluster(
        &self,
        stmt: &ast::FlashBackToTimestampStmt,
    ) -> SessionResult<()> {
        use super::mview_refresh::{rows, sql};
        let target = match &stmt.FlashbackTS {
            Some(expr) => self.evaluate_stale_read_ts(expr)?,
            None => stmt.FlashbackTSO,
        };
        self.domain
            .storage_handle()
            .with_storage(|store| -> SessionResult<()> {
                use astersql_infoschema_issyncer::{KvMetaReader, SchemaReader};
                use astersql_meta_model::group_3::{SchemaDiff, AffectedOption};
                let snapshot =
                    KvMetaReader::new(store.GetSnapshot(astersql_kv::NewVersion(target)));
                let version = store
                    .CurrentVersion("global")
                    .map_err(|e| SessionError::new(e.to_string()))?;
                let latest = KvMetaReader::new(store.GetSnapshot(version));
                let error =
                    |e: astersql_infoschema_issyncer::SyncError| SessionError::new(e.to_string());
                let ids = snapshot
                    .ListDatabases()
                    .map_err(error)?
                    .into_iter()
                    .filter(|db| {
                        matches!(
                            db.NameL.as_str(),
                            "mysql"
                                | "sys"
                                | "information_schema"
                                | "performance_schema"
                                | "metrics_schema"
                        )
                    })
                    .map(|db| db.ID)
                    .collect::<Vec<_>>();
                for version in snapshot.MaxDiffVersion().map_err(error)? + 1
                    ..=latest.MaxDiffVersion().map_err(error)?
                {
                    let Some(diff) = latest.GetSchemaDiff(version).map_err(error)? else {
                        continue;
                    };
                    let diff = SchemaDiff {
                        tp: diff.Type.code(),
                        schema_id: diff.SchemaID,
                        table_id: diff.TableID,
                        affected_options: diff
                            .AffectedOptions
                            .into_iter()
                            .map(|o| AffectedOption {
                                schema_id: o.schema_id,
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    };
                    astersql_ddl::cluster::check_system_schema_diff(
                        &diff,
                        &ids,
                        |db, id| {
                            snapshot
                                .GetTable(db, id)
                                .map(|table| table.is_some())
                                .map_err(|e| e.to_string())
                        },
                        &target.to_string(),
                    )
                    .map_err(SessionError::new)?;
                }
                Ok(())
            })?;
        let reader = ConcreteSession::new(self.domain.clone());
        reader.state.borrow_mut().in_restricted_sql = true;
        astersql_ddl::cluster::check_flashback_materialized_views(target, |ts, query| {
            if ts != 0 {
                sql(&reader, &format!("SET tidb_snapshot='{ts}'")).map_err(|e| e.to_string())?;
            }
            rows(&reader, query)
                .map_err(|e| e.to_string())?
                .first()
                .map(|row| {
                    row.first()
                        .ok_or("empty maintenance record")?
                        .parse::<i64>()
                        .map_err(|e| e.to_string())
                })
                .transpose()
        })
        .map_err(|e| SessionError::new(e.to_string()))
    }

    fn restore_database_snapshot(
        &self,
        job: &RuntimeDdlJob,
        destination: &str,
        recovery_id: i64,
    ) -> SessionResult<astersql_domain::DdlMetadataChange> {
        let drop_info = job.drop_schema.ok_or_else(|| {
            SessionError::new("flashback database: dropped database has no final schema version")
        })?;
        let (ts, reader) = self.domain.storage().with_storage(|store| {
            let now = store
                .CurrentVersion("global")
                .map_err(|e| session_error("read current version", e))?
                .Ver;
            let ts = astersql_executor::ddl::flashback_database_snapshot(
                drop_info.schema_id,
                drop_info.version,
                drop_info.start_ts,
                now,
                |key, ts| {
                    let entry = store
                        .GetSnapshot(astersql_kv::Version { Ver: ts })
                        .Get(
                            &astersql_kv::Context::default(),
                            key,
                            &[astersql_kv::GetOption::default()],
                        )
                        .map_err(|e| if astersql_kv::IsErrNotFound(&e) {
                            "flashback database: final drop schema diff is missing or inconsistent".to_owned()
                        } else {e.to_string()})?;
                    // Some KV adapters omit CommitTs. The DROP transaction itself
                    // recorded its actual store commit timestamp in job history.
                    let commit = if entry.CommitTs == 0 {
                        drop_info.commit_ts
                    } else {
                        entry.CommitTs
                    };
                    Ok((entry.Value, commit))
                },
            )
            .map_err(SessionError::new)?;
            Ok::<_, SessionError>((
                ts,
                astersql_meta::SnapshotReader::new(
                    store.GetSnapshot(astersql_kv::Version { Ver: ts }),
                ),
            ))
        })?;
        self.with_recover_gc(recovery_id, ts, |barrier| {
            self.restore_protected_database(
                job,
                destination,
                drop_info.schema_id,
                ts,
                reader,
                barrier,
            )
        })
    }

    fn restore_protected_database(
        &self,
        job: &RuntimeDdlJob,
        destination: &str,
        schema_id: i64,
        ts: u64,
        reader: astersql_meta::SnapshotReader,
        barrier: &RecoverGCBarrier,
    ) -> SessionResult<astersql_domain::DdlMetadataChange> {
        use super::mview_refresh::{rows, sql};
        use astersql_ddl::mview_recover::{
            recover_schema_materialized_view_infos, rewrite_recovered_view_schema,
        };
        use astersql_testkit_testfailpoint as fp;
        let mut db = reader
            .get_database(schema_id)
            .map_err(|e| session_error("read dropped schema", e))?
            .filter(|db| db.Name.L == job.database)
            .ok_or_else(|| {
                SessionError::new("flashback database: schema metadata missing before drop commit")
            })?;
        barrier.check().map_err(SessionError::new)?;
        db.Name = ast::NewCIStr(destination);
        db.State = astersql_meta_model::StatePublic;
        let ids = job.old_tables.iter().map(|(_, t)| t.ID).collect::<Vec<_>>();
        let mut tables = Vec::with_capacity(ids.len());
        for table in reader
            .get_tables(barrier.context(), db.ID, &ids)
            .map_err(|e| session_error("read recovered tables", e))?
        {
            barrier.check().map_err(SessionError::new)?;
            let mut table =
                table.ok_or_else(|| SessionError::new("recoverable table metadata is missing"))?;
            if !table.ForeignKeys.is_empty() {
                table = self.prepare_runtime_recovery_table(destination, &table, None)?;
            }
            rewrite_recovered_view_schema(&mut table, &job.database, destination)
                .map_err(SessionError::new)?;
            if let Some(ttl) = table.TTLInfo.as_mut() {
                ttl.Enable = false;
            }
            tables.push(table);
        }
        barrier.check().map_err(SessionError::new)?;
        let history = ConcreteSession::new(self.domain.clone());
        history.state.borrow_mut().in_restricted_sql = true;
        if tables
            .iter()
            .any(|t| t.MaterializedView.is_some() || t.MaterializedViewLog.is_some())
        {
            sql(&history, &format!("SET tidb_snapshot='{ts}'"))?;
        }
        let mut retried = false;
        loop {
            let writer = ConcreteSession::new(self.domain.clone());
            writer.state.borrow_mut().in_restricted_sql = true;
            let lock = self.domain.lock_transactional_ddl();
            sql(&writer, "BEGIN OPTIMISTIC")?;
            let mut injected = false;
            let mut must_rollback = false;
            let attempt = (|| {
                barrier.check().map_err(SessionError::new)?;
                // Runtime history stores one drop ID for the entire database.
                astersql_ddl::schema::remove_recover_schema_gc_delete_range(job.id, &[], |id| {
                    remove_recover_ranges(&writer, id, &mut must_rollback)
                        .map_err(|e| e.to_string())
                })
                .map_err(SessionError::new)?;
                barrier.check().map_err(SessionError::new)?;
                let change = {
                    let mut state = writer.state.borrow_mut();
                    let txn = state.transaction.as_mut().ok_or_else(|| {
                        SessionError::new("missing FLASHBACK DATABASE transaction")
                    })?;
                    astersql_domain::DdlMetadataService::recover_database_in_transaction(
                        txn.as_mut(),
                        db.clone(),
                        tables.clone(),
                    )
                    .map_err(|e| session_error("restore database metadata", e))?
                };
                for table in &tables {
                    barrier.check().map_err(SessionError::new)?;
                    writer.recover_policy_rows(destination, table, ts, &mut must_rollback)?;
                }
                recover_schema_materialized_view_infos(
                    &tables,
                    ts,
                    |query| rows(&history, query).map_err(|e| e.to_string()),
                    |insert| {
                        barrier.check()?;
                        sql(&writer, insert).map_err(|e| e.to_string())?;
                        if let Some(error) = fp::eval_string(
                            "github.com/pingcap/tidb/pkg/ddl/mockRecoverSchemaMaterializedViewInfoError",
                        ) {
                            injected = true;
                            return Err(error);
                        }
                        Ok(())
                    },
                ).map_err(SessionError::new)?;
                if let Some(error) =
                    fp::eval_string("github.com/pingcap/tidb/pkg/ddl/afterUpdateJobToTable")
                {
                    injected = true;
                    return Err(SessionError::new(error));
                }
                barrier.check().map_err(SessionError::new)?;
                writer.commit_ddl_transaction()?;
                Ok(change)
            })();
            drop(lock);
            match attempt {
                Ok(change) => {
                    return self
                        .domain
                        .publish_recovered_database(change)
                        .map_err(|e| session_error("publish FLASHBACK DATABASE", e));
                }
                Err(error) => {
                    sql(&writer, "ROLLBACK")?;
                    if must_rollback || injected {
                        fp::inject_value(
                            "github.com/pingcap/tidb/pkg/ddl/afterRollbackTxnForMustRollbackTxnOnError",
                            destination,
                        );
                    }
                    barrier.check().map_err(SessionError::new)?;
                    if !injected || retried {
                        return Err(error);
                    }
                    retried = true;
                }
            }
        }
    }
}
