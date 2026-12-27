// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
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

//! Masking system-table operations in the durable worker transaction.
use crate::job_worker::JobExecutionContext;
use astersql_meta::TransactionMutator;
use astersql_meta_model::{
    SchemaState,
    group_3::{Job, JobState},
};

use crate::table_mode::sql_text as quote;
use astersql_meta::masking::{SELECT_SQL as SELECT_POLICY, decode, restrict_string};
use astersql_meta_model::group_3::MaskingPolicyInfo;

/// Read every field before mutation, preserving Go's malformed-row failure order.
pub fn policies_on_table(
    context: &mut dyn JobExecutionContext,
    table: i64,
) -> Result<Vec<MaskingPolicyInfo>, String> {
    read_policies(context, &format!("table_id={table}"))
}

/// Read policies for one column; malformed policies on other columns are unrelated.
pub fn policies_on_column(
    context: &mut dyn JobExecutionContext,
    table: i64,
    column: i64,
) -> Result<Vec<MaskingPolicyInfo>, String> {
    read_policies(context, &format!("table_id={table} AND column_id={column}"))
}

fn read_policies(
    context: &mut dyn JobExecutionContext,
    predicate: &str,
) -> Result<Vec<MaskingPolicyInfo>, String> {
    let rows = context
        .query(
            &format!("{SELECT_POLICY} WHERE {predicate} ORDER BY policy_id"),
            "query-masking-policy",
        )
        .map_err(|error| {
            if error == "Table 'mysql.tidb_masking_policy' doesn't exist" {
                format!("[schema:1146]{error}")
            } else {
                error
            }
        })?;
    rows.iter().map(|row| decode(row)).collect()
}

pub(crate) fn update_policy(
    context: &mut dyn JobExecutionContext,
    p: &MaskingPolicyInfo,
    now: &str,
) -> Result<(), String> {
    write_policy(
        context,
        &format!(
            "UPDATE mysql.tidb_masking_policy SET policy_name={},db_name={},table_name={},table_id={},column_id={},column_name={},expression={},status={},masking_type={},restrict_on={},updated_at={} WHERE policy_id={}",
            quote(&p.Name.O),
            quote(&p.DBName.O),
            quote(&p.TableName.O),
            p.TableID,
            p.ColumnID,
            quote(&p.ColumnName.O),
            quote(&p.Expression),
            quote(p.Status.String()),
            quote(&p.MaskingType),
            quote(&restrict_string(p.RestrictOps)),
            quote(now),
            p.ID
        ),
        "update-masking-policy",
    )
}
/// Internal SQL can flush staged metadata even when the statement fails.
pub(crate) fn write_policy(
    context: &mut dyn JobExecutionContext,
    sql: &str,
    label: &str,
) -> Result<(), String> {
    context.mark_masking_policy_transaction();
    context.query(sql, label).map(|_| ())
}

pub fn recovered_policy_insert(
    row: &[String],
    db: &str,
    table: &astersql_meta_model::TableInfo,
) -> Result<String, String> {
    use astersql_meta_model::ast::NewCIStr;
    let mut p = decode(row)?;
    let column = table
        .Columns
        .iter()
        .find(|c| c.ID == p.ColumnID)
        .ok_or_else(|| {
            format!(
                "[schema:1054]Unknown column '{}' in '{}'",
                p.ColumnName.O, table.Name.O
            )
        })?;
    p.DBName = NewCIStr(db);
    p.TableName = table.Name.clone();
    p.Expression = crate::persistent_modify_column::rewrite(
        &p.Expression,
        &p.ColumnName.O,
        &column.Name.O,
        true,
        true,
    )?;
    p.ColumnName = column.Name.clone();
    Ok(insert_policy_sql(&p))
}

fn insert_policy_sql(policy: &MaskingPolicyInfo) -> String {
    let restrict = restrict_string(policy.RestrictOps);
    format!(
        "INSERT INTO mysql.tidb_masking_policy \
         (policy_name,db_name,table_name,table_id,column_name,column_id,expression,status,\
         masking_type,restrict_on,created_at,updated_at,created_by) \
         VALUES ({},{},{},{},{},{},{},{},{},{},{},{},{})",
        quote(&policy.Name.O),
        quote(&policy.DBName.O),
        quote(&policy.TableName.O),
        policy.TableID,
        quote(&policy.ColumnName.O),
        policy.ColumnID,
        quote(&policy.Expression),
        quote(policy.Status.String()),
        quote(&policy.MaskingType),
        quote(&restrict),
        quote(&policy.CreatedAt.format("%Y-%m-%d %H:%M:%S%.6f").to_string()),
        quote(&policy.UpdatedAt.format("%Y-%m-%d %H:%M:%S%.6f").to_string()),
        quote(&policy.CreatedBy),
    )
}

pub fn insert_policy(
    context: &mut dyn JobExecutionContext,
    policy: &mut astersql_meta_model::group_3::MaskingPolicyInfo,
) -> Result<(), String> {
    let sql = insert_policy_sql(policy);
    write_policy(context, &sql, "create-masking-policy")?;
    let rows = context.query("SELECT LAST_INSERT_ID()", "last-insert-id-masking-policy")?;
    if rows.len() != 1 {
        return Err(format!(
            "unexpected last insert id row count: {}",
            rows.len()
        ));
    }
    policy.ID = rows[0]
        .first()
        .ok_or("missing last insert id")?
        .parse::<i64>()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn drop_policies_by_database(
    context: &mut dyn JobExecutionContext,
    database: &str,
) -> Result<(), String> {
    let sql = format!(
        "DELETE FROM mysql.tidb_masking_policy WHERE LOWER(db_name)={}",
        quote(&database.to_lowercase())
    );
    match write_policy(context, &sql, "drop-masking-policies-by-db") {
        Err(error)
            if matches!(
                error.as_str(),
                "Table 'mysql.tidb_masking_policy' doesn't exist"
                    | "[schema:1146]Table 'mysql.tidb_masking_policy' doesn't exist"
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn delete_policies(
    context: &mut dyn JobExecutionContext,
    policies: Vec<MaskingPolicyInfo>,
) -> Result<(), String> {
    for policy in policies {
        let id = policy.ID;
        write_policy(
            context,
            &format!("DELETE FROM mysql.tidb_masking_policy WHERE policy_id={id}"),
            "drop-masking-policy",
        )?;
    }
    Ok(())
}

pub fn drop_policies_on_table(
    context: &mut dyn JobExecutionContext,
    table: i64,
) -> Result<(), String> {
    let policies = policies_on_table(context, table)?;
    delete_policies(context, policies)
}

pub(crate) fn drop_policies_on_column(
    context: &mut dyn JobExecutionContext,
    table: i64,
    column: i64,
) -> Result<(), String> {
    let policies = policies_on_column(context, table, column)?;
    delete_policies(context, policies)
}

pub fn drop_mview_dependency_error(table: &astersql_meta_model::TableInfo) -> Option<&'static str> {
    table.MaterializedView.as_ref()?;
    let base = table.MaterializedViewBase.as_ref()?;
    if !base.MViewIDs.is_empty() {
        Some("[ddl:8200]Unsupported DROP MATERIALIZED VIEW with materialized view dependencies")
    } else if base.MLogID != 0 {
        Some("[ddl:8200]Unsupported DROP MATERIALIZED VIEW with materialized view log")
    } else {
        None
    }
}

pub fn drop_table(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<i64, String> {
    let args = astersql_meta_model::group_2::GetDropTableArgs(job).map_err(|e| {
        job.state = JobState::Cancelled;
        e.to_string()
    })?;
    let mut table = None;
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        let mut meta=TransactionMutator::new(txn);
        if meta.get_database(job.schema_id)?.is_none() {
            job.state=JobState::Cancelled;
            return Err(format!("[schema:1049]Unknown database '(Schema ID {})'",job.schema_id));
        }
        let mut t=meta.get_table(job.schema_id,job.table_id)?.ok_or_else(|| {
            job.state=JobState::Cancelled;
            format!("[schema:1146]Table '(Schema ID {}).(Table ID {})' doesn't exist",job.schema_id,job.table_id)
        })?;
        match t.State {
            SchemaState::Public => {
                if job.tp==astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW && let Some(error)=drop_mview_dependency_error(&t) {
                    job.state=JobState::Cancelled;
                    return Err(error.into());
                }
                let kind=if t.MaterializedViewLog.is_some() {Some("materialized view log table")}
                    else if t.MaterializedView.is_some() {Some("materialized view table")}
                    else if t.MaterializedViewShadow.is_some() {
                        if job.tp == astersql_meta_model::group_3::ACTION_DROP_TABLE {
                            astersql_util_mviewutil::check_shadow_drop(&t)
                                .inspect_err(|_| job.state = JobState::Cancelled)?;
                        }
                        None
                    }
                    else if t.MaterializedViewBase.as_ref().is_some_and(|b| !b.MViewIDs.is_empty()) {Some("base table with materialized view dependencies")}
                    else if t.MaterializedViewBase.as_ref().is_some_and(|b| b.MLogID!=0) {Some("base table with materialized view log")} else {None};
                if let Some(kind)=kind.filter(|_| job.tp == astersql_meta_model::group_3::ACTION_DROP_TABLE) {
                    job.state=JobState::Cancelled;
                    return Err(format!("[ddl:8200]Unsupported DDL operation: DROP TABLE on {kind}"));
                }
                if job.tp == astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW
                    && t.MaterializedView.is_none()
                {
                    job.state = JobState::Cancelled;
                    return Err(format!(
                        "[ddl:1347]'{}' is not MATERIALIZED VIEW",
                        t.Name.O
                    ));
                }
                if job.tp
                    == astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW_SHADOW
                    && t.MaterializedViewShadow.is_none()
                {
                    job.state = JobState::Cancelled;
                    return Err(format!(
                        "[ddl:1347]'{}' is not MATERIALIZED VIEW SHADOW TABLE",
                        t.Name.O
                    ));
                }
                if job.tp == astersql_meta_model::group_3::ACTION_DROP_MATERIALIZED_VIEW_LOG {
                    let Some(log) = t.MaterializedViewLog.as_ref() else {
                        job.state = JobState::Cancelled;
                        return Err(format!(
                            "[ddl:1347]'{}' is not MATERIALIZED VIEW LOG",
                            t.Name.O
                        ));
                    };
                    if !log.DependentMViewIDs.is_empty() {
                        let base = meta.get_table(job.schema_id, log.BaseTableID)?;
                        let base_name = base.map_or_else(
                            || format!("(Table ID {})", log.BaseTableID),
                            |base| base.Name.O,
                        );
                        job.state = JobState::Cancelled;
                        return Err(format!(
                            "cannot drop materialized view log on {}.{}: dependent materialized views exist",
                            job.schema_name, base_name
                        ));
                    }
                }
                if astersql_sessionctx_vardef::EnableForeignKey.Load() && args.FKCheck {
                    for db in meta.list_databases()? {
                        for child in meta.list_tables(db.ID)? {
                            // Older jobs may still list the whole statement. Exempt
                            // only the relation this job is actually dropping.
                            if db.ID == job.schema_id && child.ID == job.table_id {
                                continue;
                            }
                            for fk in &child.ForeignKeys {
                                if crate::foreign_key::enforced_foreign_key_parent(&db.Name.L, fk)
                                    == Some((job.schema_name.as_str(), t.Name.L.as_str()))
                                {
                                    job.state = JobState::Cancelled;
                                    return Err(format!(
                                        "[ddl:1701]Cannot truncate a table referenced in a foreign key constraint (`{}`.`{}` CONSTRAINT `{}`)",
                                        db.Name.O, child.Name.O, fk.Name.O
                                    ));
                                }
                            }
                        }
                    }
                }
                t.State=SchemaState::WriteOnly;
            }
            SchemaState::WriteOnly => t.State=SchemaState::DeleteOnly,
            SchemaState::DeleteOnly => t.State=SchemaState::None,
            state => return Err(format!("[ddl:8210]Invalid table state: {state:?}")),
        }
        table=Some(t);
        Ok(Vec::new())
    })?;
    let mut t = table.unwrap();
    if t.State == SchemaState::WriteOnly && t.TTLInfo.is_some() {
        context.delete_drop_table_ttl(t.ID).map_err(|error| {
            job.state = JobState::Cancelled;
            error
        })?;
    }
    if t.State == SchemaState::None {
        drop_policies_on_table(context, t.ID)?;
    }
    let mut affected = Vec::new();
    context.with_transaction(&mut |txn| {
        let mut meta = TransactionMutator::new(txn);
        version = meta.gen_schema_version()?;
        meta.update_table(job.schema_id, &mut t)?;
        if t.State == SchemaState::None {
            affected = update_materialized_view_dependencies(&mut meta, job, &t)?;
            // Identity ownership is stored on the column, independently of
            // the serving process. Remove its sequence in this final owner
            // transaction and invalidate both identities in the schema diff.
            for identity in t
                .Columns
                .iter()
                .filter_map(|c| c.PostgreSQLIdentity.as_ref())
            {
                let sequence = meta.get_table(job.schema_id, identity.SequenceID)?;
                if !sequence.is_some_and(|sequence| sequence.IsSequence()) {
                    return Err("identity owned sequence is missing or is not a sequence".into());
                }
                meta.drop_table_and_auto_ids(job.schema_id, identity.SequenceID)?;
                affected.push(identity.SequenceID);
            }
            // Ordinary OWNED BY is stored on the sequence, not the owner
            // column. Publish its removal with the same owner transaction.
            for sequence in meta.list_tables(job.schema_id)? {
                if sequence.IsSequence()
                    && sequence
                        .PostgreSQLSequenceOwner
                        .is_some_and(|(id, _)| id == t.ID)
                {
                    meta.drop_table_and_auto_ids(job.schema_id, sequence.ID)?;
                    affected.push(sequence.ID);
                }
            }
            meta.drop_table_and_auto_ids(job.schema_id, job.table_id)?;
        }
        if affected.is_empty() {
            meta.set_table_schema_diff(job, version)?;
        } else {
            meta.set_drop_mview_schema_diff(job, version, &affected)?;
        }
        Ok(Vec::new())
    })?;
    if t.State == SchemaState::None {
        if t.MaterializedView.is_some() {
            context.mark_must_rollback_transaction_on_error();
            context.query(
                &format!(
                    "DELETE FROM mysql.tidb_mview_refresh_info WHERE MVIEW_ID={}",
                    t.ID
                ),
                "mview-refresh-info-delete",
            )?;
            context.query(
                &format!(
                    "DELETE FROM mysql.tidb_mview_fast_refresh_source_info WHERE MVIEW_ID={}",
                    t.ID
                ),
                "mview-refresh-source-delete",
            )?;
            let _ = context.query(
                &format!(
                    "DELETE FROM mysql.tidb_mview_refresh_alert WHERE MVIEW_ID={}",
                    t.ID
                ),
                "mview-refresh-alert-delete",
            );
        }
        if t.MaterializedViewLog.is_some() {
            context.mark_must_rollback_transaction_on_error();
            context.query(
                &format!(
                    "DELETE FROM mysql.tidb_mlog_purge_info WHERE MLOG_ID={}",
                    t.ID
                ),
                "mlog-purge-info-delete",
            )?;
        }
        if t.TiFlashReplica.is_some() {
            let _ = context.cleanup_drop_table_resources(&t);
        }
        crate::persistent_actions::async_notify_event(
            context,
            job,
            -1,
            astersql_ddl_notifier::NewDropTableEvent(Some(Box::new(t.clone()))),
        )?;
        let _ = context.delete_drop_table_affinity(&t);
        let partitions = t
            .GetPartitionInfo()
            .map(|p| p.Definitions.iter().map(|d| d.ID).collect())
            .unwrap_or_default();
        let rules = context.drop_table_rule_ids(&job.schema_name, &t)?;
        job.finish_table_job(
            JobState::Done,
            SchemaState::None,
            version,
            std::sync::Arc::new(t.clone()),
        );
        let finished = astersql_meta_model::group_2::DropTableArgs {
            StartKey: astersql_tablecodec::EncodeTablePrefix(job.table_id).0,
            OldPartitionIDs: partitions,
            OldRuleIDs: rules,
            ..Default::default()
        };
        job.raw_args = serde_json::to_vec(&if job.version
            == astersql_meta_model::group_3::JobVersion::V1
        {
            use astersql_meta_model::group_2::FinishedJobArgs;
            serde_json::Value::Array(finished.getFinishedArgsV1(job))
        } else {
            serde_json::to_value(&finished).map_err(|e| e.to_string())?
        })
        .map_err(|e| e.to_string())?;
    }
    job.schema_state = t.State;
    Ok(version)
}

fn update_materialized_view_dependencies(
    meta: &mut TransactionMutator<'_>,
    job: &Job,
    dropping: &astersql_meta_model::TableInfo,
) -> Result<Vec<i64>, String> {
    let mut affected = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(view) = &dropping.MaterializedView {
        for base_id in &view.BaseTableIDs {
            if !seen.insert(*base_id) {
                continue;
            }
            let Some(mut base) = meta.get_table(job.schema_id, *base_id)? else {
                continue;
            };
            let log_id = base
                .MaterializedViewBase
                .as_ref()
                .map_or(0, |info| info.MLogID);
            if let Some(info) = base.MaterializedViewBase.as_mut() {
                info.MViewIDs.retain(|id| *id != job.table_id);
                if info.MLogID == 0 && info.MViewIDs.is_empty() {
                    base.MaterializedViewBase = None;
                }
            }
            meta.update_table(job.schema_id, &mut base)?;
            affected.push(*base_id);
            if log_id == 0 {
                continue;
            }
            let Some(mut log) = meta.get_table(job.schema_id, log_id)? else {
                continue;
            };
            let Some(info) = log.MaterializedViewLog.as_mut() else {
                continue;
            };
            if info.BaseTableID != *base_id {
                continue;
            }
            let before = info.DependentMViewIDs.len();
            info.DependentMViewIDs.retain(|id| *id != job.table_id);
            if info.DependentMViewIDs.len() != before {
                meta.update_table(job.schema_id, &mut log)?;
                affected.push(log_id);
            }
        }
    } else if let Some(log) = &dropping.MaterializedViewLog {
        if let Some(mut base) = meta.get_table(job.schema_id, log.BaseTableID)? {
            if let Some(info) = base.MaterializedViewBase.as_mut() {
                if info.MLogID == job.table_id {
                    info.MLogID = 0;
                }
                if info.MLogID == 0 && info.MViewIDs.is_empty() {
                    base.MaterializedViewBase = None;
                }
            }
            meta.update_table(job.schema_id, &mut base)?;
            affected.push(log.BaseTableID);
        }
    }
    Ok(affected)
}

pub(crate) fn update_policy_names(
    context: &mut dyn JobExecutionContext,
    id: i64,
    schema: &str,
    table: &str,
) -> Result<(), String> {
    for policy in policies_on_table(context, id)? {
        if policy.DBName.O == schema && policy.TableName.O == table {
            continue;
        }
        let now = context.masking_policy_timestamp()?;
        write_policy(
            context,
            &format!(
                "UPDATE mysql.tidb_masking_policy SET db_name={},table_name={},expression={},updated_at={} WHERE policy_id={}",
                quote(schema),
                quote(table),
                quote(&crate::persistent_modify_column::rewrite(
                    &policy.Expression,
                    "",
                    "",
                    true,
                    false
                )?),
                quote(&now),
                policy.ID
            ),
            "update-masking-policy-names",
        )?;
    }
    Ok(())
}

fn rewrite_foreign_keys_after_rename(
    meta: &mut TransactionMutator<'_>,
    bindings: &crate::table::RenameForeignKeyBindings,
) -> Result<Vec<(i64, i64)>, String> {
    let mut affected = Vec::new();
    for db in meta.list_databases()? {
        for mut child in meta.list_tables(db.ID)? {
            let mut changed = false;
            for foreign_key in &mut child.ForeignKeys {
                if foreign_key.Version >= astersql_meta_model::FKVersion1 {
                    changed |= bindings.rewrite(foreign_key, "", false);
                }
            }
            if changed {
                meta.update_table(db.ID, &mut child)?;
                affected.push((db.ID, child.ID));
            }
        }
    }
    Ok(affected)
}

pub fn rename_tables(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<i64, String> {
    use astersql_meta_model::group_2::{GetRenameTableArgs, GetRenameTablesArgs};
    use std::collections::{BTreeMap, BTreeSet};

    let infos = if job.tp == 14 {
        let mut info = GetRenameTableArgs(job).map_err(|e| {
            job.state = JobState::Cancelled;
            e.to_string()
        })?;
        info.TableID = job.table_id;
        vec![info]
    } else {
        GetRenameTablesArgs(job)
            .map_err(|e| {
                job.state = JobState::Cancelled;
                e.to_string()
            })?
            .RenameTableInfos
    };
    let finishing = job.schema_state == SchemaState::Public;
    let final_schema_by_id: BTreeMap<_, _> = infos
        .iter()
        .map(|info| (info.TableID, info.NewSchemaID))
        .collect();
    let mut final_names = BTreeMap::new();
    let mut bindings = crate::table::RenameForeignKeyBindings::default();
    let foreign_keys_enabled = !finishing && astersql_sessionctx_vardef::EnableForeignKey.Load();
    let mut finished = Vec::new();
    let mut affected = Vec::new();
    for info in &infos {
        if job.tp == 47 {
            job.table_id = info.TableID;
            job.table_name = info.OldTableName.L.clone();
        }
        let mut table = None;
        let mut database = None;
        let mut old_table_name = String::new();
        context.with_transaction(&mut |txn| {
            let mut meta = TransactionMutator::new(txn);
            let new_schema_id = if finishing {
                final_schema_by_id[&info.TableID]
            } else {
                info.NewSchemaID
            };
            let new_db = meta.get_database(new_schema_id)?.ok_or_else(|| {
                job.state = JobState::Cancelled;
                format!("[schema:1049]Unknown database 'schema-ID: {new_schema_id}'")
            })?;
            if !finishing
                && meta
                    .list_tables(info.NewSchemaID)?
                    .iter()
                    .any(|t| t.Name.L == info.NewTableName.L)
            {
                job.state = JobState::Cancelled;
                return Err(format!(
                    "[schema:1050]Table '{}' already exists",
                    info.NewTableName.O
                ));
            }
            let old_db = if finishing {
                new_schema_id
            } else {
                info.OldSchemaID
            };
            let mut t = meta.get_table(old_db, info.TableID)?.ok_or_else(|| {
                job.state = JobState::Cancelled;
                format!(
                    "[schema:1146]Table '(Schema ID {}).(Table ID {})' doesn't exist",
                    old_db, info.TableID
                )
            })?;
            if !finishing && t.State != SchemaState::Public {
                job.state = JobState::Cancelled;
                return Err(format!(
                    "[ddl:8210]table {} is not in public, but {:?}",
                    t.Name.O, t.State
                ));
            }
            old_table_name = t.Name.L.clone();
            if !finishing {
                // Rename preserves all auto-ID fields in the original schema.
                txn_delete_table(&mut meta, old_db, t.ID)?;
                if t.AutoIDSchemaID == 0 && info.NewSchemaID != old_db {
                    t.AutoIDSchemaID = old_db;
                }
                if info.NewSchemaID == t.AutoIDSchemaID {
                    t.AutoIDSchemaID = 0;
                }
                t.Name = astersql_meta_model::ast::CIStr {
                    O: info.NewTableName.O.clone(),
                    L: info.NewTableName.L.clone(),
                };
                // Match canonical rename publication: a PG namespace retains
                // its durable ID while its logical relation name changes.
                if let Some((namespace, logical)) = t.PostgreSQLNamespace.as_mut() {
                    *logical = t
                        .Name
                        .O
                        .strip_prefix(&format!("__astersql_pg_{namespace}_"))
                        .ok_or("relation rename cannot change namespace")?
                        .to_owned();
                }
                // Invalidate cached name-to-ID bindings when publishing the new name.
                t.Revision = t.Revision.wrapping_add(1);
                meta.create_table(info.NewSchemaID, &t)?;
                bindings.record(
                    t.ID,
                    &info.OldSchemaName.L,
                    &old_table_name,
                    &new_db.Name,
                    &t.Name,
                );
                if job.tp == 14 && foreign_keys_enabled {
                    affected = rewrite_foreign_keys_after_rename(&mut meta, &bindings)?;
                }
            }
            table = Some(t);
            database = Some(new_db);
            Ok(Vec::new())
        })?;
        let table = table.unwrap();
        if !finishing {
            let old_name = old_table_name.as_str();
            context
                .update_table_labels(
                    &info.OldSchemaName.L,
                    old_name,
                    &database.as_ref().unwrap().Name.L,
                    &table,
                    true,
                )
                .map_err(|e| {
                    job.state = JobState::Cancelled;
                    format!("failed to update the label rule to PD: {e}")
                })?;
            final_names.insert(table.ID, (database.unwrap().Name.O, table.Name.O.clone()));
        }
        finished.push(std::sync::Arc::new(table));
    }
    if job.tp == 47 && foreign_keys_enabled {
        context.with_transaction(&mut |txn| {
            affected =
                rewrite_foreign_keys_after_rename(&mut TransactionMutator::new(txn), &bindings)?;
            Ok(Vec::new())
        })?;
    }
    for (id, (schema, table)) in final_names {
        update_policy_names(context, id, &schema, &table)?;
    }
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        let mut meta = TransactionMutator::new(txn);
        let first = &infos[0];
        let mut published = BTreeSet::from([first.TableID]);
        let schema_diff_entry = |info: &astersql_meta_model::group_2::RenameTableArgs| {
            let final_schema = final_schema_by_id[&info.TableID];
            let old_schema = if finishing {
                final_schema
            } else {
                info.OldSchemaID
            };
            (old_schema, final_schema)
        };
        let mut options = Vec::new();
        for info in &infos[1..] {
            if published.insert(info.TableID) {
                let (old_schema, final_schema) = schema_diff_entry(info);
                options.push(serde_json::json!({
                    "schema_id": final_schema, "old_schema_id": old_schema,
                    "table_id": info.TableID, "old_table_id": info.TableID,
                }));
            }
        }
        for (database_id, table_id) in &affected {
            if published.insert(*table_id) {
                options.push(serde_json::json!({
                    "schema_id": database_id, "old_schema_id": database_id,
                    "table_id": table_id, "old_table_id": table_id,
                }));
            }
        }
        version = meta.gen_schema_version()?;
        let (old_schema, final_schema) = schema_diff_entry(first);
        let diff = serde_json::json!({
            "version": version, "type": job.tp,
            "schema_id": final_schema, "old_schema_id": old_schema,
            "table_id": first.TableID, "old_table_id": 0,
            "regenerate_schema_map": false,
            "affected_options": if job.tp == 47 || !options.is_empty() {
                serde_json::json!(options)
            } else {
                serde_json::Value::Null
            },
        });
        txn.Set(
            astersql_meta::transaction_meta_string_key(format!("Diff:{version}").as_bytes()),
            serde_json::to_vec(&diff).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok(Vec::new())
    })?;
    job.schema_state = SchemaState::Public;
    if finishing {
        if job.tp == 14 {
            job.finish_table_job(
                JobState::Done,
                SchemaState::Public,
                version,
                finished.pop().unwrap(),
            );
        } else {
            job.finish_multiple_table_job(JobState::Done, SchemaState::Public, version, finished);
        }
    }
    Ok(version)
}
fn txn_delete_table(meta: &mut TransactionMutator<'_>, db: i64, id: i64) -> Result<(), String> {
    meta.drop_table_only(db, id)
}

pub(crate) fn update_policy_table_id(
    context: &mut dyn JobExecutionContext,
    old_id: i64,
    new_id: i64,
) -> Result<(), String> {
    // Internal SQL may flush the old table deletion out of the statement stage.
    context.mark_must_rollback_transaction_on_error();
    let policies = policies_on_table(context, old_id)?;
    if policies.is_empty() {
        return Ok(());
    }
    let now = context.masking_policy_timestamp()?;
    for policy in policies {
        write_policy(
            context,
            &format!(
                "UPDATE mysql.tidb_masking_policy SET table_id={},updated_at={} WHERE policy_id={}",
                new_id,
                quote(&now),
                policy.ID
            ),
            "update-masking-policy-table-id",
        )?;
    }
    Ok(())
}

pub fn truncate_table(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<i64, String> {
    let mut args = astersql_meta_model::group_2::GetTruncateTableArgs(job).map_err(|e| {
        job.state = JobState::Cancelled;
        e.to_string()
    })?;
    let mut table = None;
    context.with_transaction(&mut |txn| {
        let meta=TransactionMutator::new(txn);
        let t=crate::persistent_actions::public_table(&meta,job)?;
        if t.IsView() || t.IsSequence() {job.state=JobState::Cancelled;return Err(format!("[schema:1146]Table '{}.{}' doesn't exist",job.schema_name,t.Name.O));}
        check_materialized_view(&t,"TRUNCATE TABLE").map_err(|e|{job.state=JobState::Cancelled;e})?;
        if astersql_sessionctx_vardef::EnableForeignKey.Load() && args.FKCheck {
            for db in meta.list_databases()? {
                for child in meta.list_tables(db.ID)? {
                    if child.ID==t.ID && db.ID==job.schema_id {continue;}
                    for fk in child.ForeignKeys {
                        if fk.Version>=1 && fk.RefSchema.L==job.schema_name && fk.RefTable.L==t.Name.L {
                            job.state=JobState::Cancelled;
                            return Err(format!("[ddl:1701]Cannot truncate a table referenced in a foreign key constraint (`{}`.`{}` CONSTRAINT `{}`)",db.Name.O,child.Name.O,fk.Name.O));
                        }
                    }
                }
            }
        }
        table=Some(t);
        Ok(Vec::new())
    })?;
    let old = table.unwrap();
    if old
        .Affinity
        .as_ref()
        .is_some_and(|a| a.Level == "partition")
    {
        let count = old.GetPartitionInfo().map_or(0, |p| p.Definitions.len());
        if count > args.NewPartitionIDs.len() {
            // Commit the reservation with the queue row before issuing any PD request.
            let missing = (count - args.NewPartitionIDs.len()) as i64;
            context.with_transaction(&mut |txn| {
                let last = astersql_kv::IncInt64(
                    txn,
                    &astersql_meta::transaction_meta_string_key(b"NextGlobalID"),
                    missing,
                )
                .map_err(|e| e.to_string())?;
                args.NewPartitionIDs.extend(last - missing + 1..=last);
                Ok(Vec::new())
            })?;
            use astersql_meta_model::group_2::JobArgsCompat;
            job.FillArgs(args);
            job.encode(true).map_err(|e| e.to_string())?;
            return Ok(0);
        }
    }
    let mut t = old.clone();
    if t.TTLInfo.is_some() {
        context.delete_drop_table_ttl(t.ID).map_err(|e| {
            job.state = JobState::Cancelled;
            e
        })?;
        if t.TTLInfo.as_ref().is_some_and(|ttl| ttl.Enable) {
            let mut new = t.clone();
            new.ID = args.NewTableID;
            if let Err(error) = context.register_create_table_ttl(&new) {
                if let Err(compensation) = context.register_create_table_ttl(&old) {
                    astersql_util_logutil::log::background_logger().warn(format!("truncate_ttl_restore_old_registration_failed oldTableID={} newTableID={} compensation={compensation} registerNewTableErr={error}",old.ID,new.ID));
                }
                job.state = JobState::Cancelled;
                return Err(error);
            }
        }
    }
    context.with_transaction(&mut |txn| {
        TransactionMutator::new(txn)
            .drop_table_and_auto_ids(job.schema_id, job.table_id)
            .map_err(|e| {
                job.state = JobState::Cancelled;
                e
            })?;
        Ok(Vec::new())
    })?;
    if t.TiFlashReplica.is_some() {
        let _ = context.cleanup_drop_table_resources(&t);
    }
    context.with_transaction(&mut |txn| {
        if let Some(partition) = t.Partition.as_mut().filter(|p| p.Enable) {
            args.OldPartitionIDs = partition.Definitions.iter().map(|d| d.ID).collect();
            while args.NewPartitionIDs.len() < partition.Definitions.len() {
                args.NewPartitionIDs.push(
                    astersql_kv::IncInt64(
                        txn,
                        &astersql_meta::transaction_meta_string_key(b"NextGlobalID"),
                        1,
                    )
                    .map_err(|e| e.to_string())?,
                );
            }
            for (index, def) in partition.Definitions.iter_mut().enumerate() {
                if def.PlacementPolicyRef.is_some() {
                    args.OldPartIDsWithPolicy.push(def.ID);
                    args.NewPartIDsWithPolicy.push(args.NewPartitionIDs[index]);
                }
                def.ID = args.NewPartitionIDs[index];
            }
        }
        Ok(Vec::new())
    })?;
    let mut label_table = t.clone();
    label_table.ID = args.NewTableID;
    context
        .update_table_labels(
            &job.schema_name,
            &t.Name.L,
            &job.schema_name,
            &label_table,
            false,
        )
        .map_err(|e| {
            job.state = JobState::Cancelled;
            format!("failed to update the label rule to PD: {e}")
        })?;
    if let Some(replica) = t.TiFlashReplica.as_mut() {
        let mut replica_table = label_table.clone();
        replica_table.TiFlashReplica = Some(replica.clone());
        context
            .configure_create_table_replica(&replica_table)
            .map_err(|e| {
                job.state = JobState::Cancelled;
                e
            })?;
        replica.Available = false;
        replica.AvailablePartitionIDs.clear();
    }
    t.ID = args.NewTableID;
    update_policy_table_id(context, old.ID, t.ID)?;
    let mut bundles = Vec::new();
    context.with_transaction(&mut |txn| {
        let meta = TransactionMutator::new(txn);
        let projected =
            serde_json::from_value(serde_json::to_value(&t).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        bundles = astersql_ddl_placement::NewFullTableBundles(
            &crate::persistent_create_table::Policies(&meta),
            &projected,
        )
        .map_err(|e| {
            job.state = JobState::Cancelled;
            e.to_string()
        })?;
        Ok(Vec::new())
    })?;
    if !bundles.is_empty() {
        context.put_create_table_bundles(&bundles).map_err(|e| {
            job.state = JobState::Cancelled;
            format!("failed to notify PD the placement rules: {e}")
        })?;
    }
    context.with_transaction(&mut |txn| {
        TransactionMutator::new(txn)
            .create_table(job.schema_id, &t)
            .map_err(|e| {
                job.state = JobState::Cancelled;
                e
            })?;
        Ok(Vec::new())
    })?;
    if t.Affinity.is_some() {
        context.create_table_affinity(&t).map_err(|e| {
            job.state = JobState::Cancelled;
            e
        })?;
    }
    // The Done job will remove old groups after this transaction commits.
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        version=TransactionMutator::new(txn).gen_schema_version()?;
        let options:Vec<_>=args.OldPartIDsWithPolicy.iter().zip(&args.NewPartIDsWithPolicy).map(|(old,new)|serde_json::json!({"schema_id":0,"old_schema_id":0,"table_id":new,"old_table_id":old})).collect();
        let diff=serde_json::json!({"version":version,"type":job.tp,"schema_id":job.schema_id,"table_id":t.ID,"old_table_id":job.table_id,"old_schema_id":0,"regenerate_schema_map":false,"affected_options":if options.is_empty(){serde_json::Value::Null}else{serde_json::json!(options)}});
        txn.Set(astersql_meta::transaction_meta_string_key(format!("Diff:{version}").as_bytes()),serde_json::to_vec(&diff).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
        Ok(Vec::new())
    })?;
    crate::persistent_actions::async_notify_event(
        context,
        job,
        -1,
        astersql_ddl_notifier::NewTruncateTableEvent(
            Some(Box::new(t.clone())),
            Some(Box::new(old)),
        ),
    )?;
    job.finish_table_job(
        JobState::Done,
        SchemaState::Public,
        version,
        std::sync::Arc::new(t),
    );
    use astersql_meta_model::group_2::FinishedJobArgs;
    job.raw_args = serde_json::to_vec(&if job.version
        == astersql_meta_model::group_3::JobVersion::V1
    {
        serde_json::Value::Array(args.getFinishedArgsV1(job))
    } else {
        serde_json::to_value(args).map_err(|e| e.to_string())?
    })
    .map_err(|e| e.to_string())?;
    job.args.clear();
    Ok(version)
}
fn check_materialized_view(t: &astersql_meta_model::TableInfo, op: &str) -> Result<(), String> {
    let kind = if t.MaterializedViewLog.is_some() {
        Some("materialized view log table")
    } else if t.MaterializedView.is_some() {
        Some("materialized view table")
    } else if t.MaterializedViewShadow.is_some() {
        Some("materialized view shadow table")
    } else if t
        .MaterializedViewBase
        .as_ref()
        .is_some_and(|b| !b.MViewIDs.is_empty())
    {
        Some("base table with materialized view dependencies")
    } else if t
        .MaterializedViewBase
        .as_ref()
        .is_some_and(|b| b.MLogID != 0)
    {
        Some("base table with materialized view log")
    } else {
        None
    };
    if let Some(kind) = kind {
        Err(format!(
            "[ddl:8200]Unsupported DDL operation: {op} on {kind}"
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn reschedule(job: &mut Job, p: &MaskingPolicyInfo) -> bool {
    let mut targets = job.get_involving_schema_info();
    let Some(target) = targets.iter_mut().find(|target| !target.table.is_empty()) else {
        return false;
    };
    if target.database == p.DBName.L && target.table == p.TableName.L {
        return false;
    }
    target.database.clone_from(&p.DBName.L);
    target.table.clone_from(&p.TableName.L);
    job.involving_schema_info = targets;
    true
}

pub(crate) fn merge_alter(
    p: &mut MaskingPolicyInfo,
    submitted: &MaskingPolicyInfo,
    action: u8,
) -> Result<(), String> {
    use astersql_meta_model::group_3::{
        MaskingPolicyAlterDisable as DISABLE, MaskingPolicyAlterEnable as ENABLE,
        MaskingPolicyAlterExpression as EXPRESSION, MaskingPolicyAlterRestrictOn as RESTRICT,
    };
    match action {
        ENABLE | DISABLE => p.Status = submitted.Status,
        RESTRICT => p.RestrictOps = submitted.RestrictOps,
        _ => {
            let expression = crate::persistent_modify_column::rewrite(
                &submitted.Expression,
                &submitted.ColumnName.O,
                &p.ColumnName.O,
                false,
                true,
            )?;
            p.Expression = if submitted.ColumnName.L == p.ColumnName.L {
                submitted.Expression.clone()
            } else {
                expression
            };
            p.MaskingType.clone_from(&submitted.MaskingType);
            if action != EXPRESSION {
                p.Status = submitted.Status;
                p.RestrictOps = submitted.RestrictOps;
            }
        }
    }
    p.UpdatedAt = submitted.UpdatedAt;
    Ok(())
}

fn bind_target(
    context: &mut dyn JobExecutionContext,
    p: &mut MaskingPolicyInfo,
) -> Result<(), String> {
    context.with_transaction(&mut |txn| {
        let meta = TransactionMutator::new(txn);
        for db in meta.list_databases()? {
            let Some(table) = meta.get_table(db.ID, p.TableID)? else {
                continue;
            };
            let col = table
                .Columns
                .iter()
                .find(|c| c.ID == p.ColumnID)
                .ok_or_else(|| {
                    format!(
                        "[schema:1054]Unknown column '{}' in '{}'",
                        p.ColumnName.O, table.Name.O
                    )
                })?;
            if table.IsView() || table.IsSequence() {
                return Err(format!(
                    "[ddl:1347]'{}.{}' is not BASE TABLE",
                    db.Name.O, table.Name.O
                ));
            }
            if table.TempTableType != astersql_meta_model::TempTableNone {
                return Err("[ddl:8200]Unsupported masking policy on temporary table".into());
            }
            if matches!(
                db.Name.L.as_str(),
                "mysql" | "sys" | "performance_schema" | "information_schema" | "metrics_schema"
            ) {
                return Err(
                    "[ddl:8200]Unsupported DDL operation: masking policy on system table".into(),
                );
            }
            crate::persistent_modify_column::check_policy_column(col)?;
            p.DBName = db.Name;
            p.TableName = table.Name;
            p.ColumnName = col.Name.clone();
            return Ok(Vec::new());
        }
        Err(format!(
            "[schema:1146]Table '{}.{}' doesn't exist",
            p.DBName.O, p.TableName.O
        ))
    })?;
    Ok(())
}

fn mutate_policy(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<bool, String> {
    use astersql_meta_model::group_3::{
        ACTION_CREATE_MASKING_POLICY as CREATE, ACTION_DROP_MASKING_POLICY as DROP,
    };
    let args = astersql_meta_model::group_2::GetMaskingPolicyArgs(job)?;
    let submitted = args.Policy.as_deref();
    if job.tp != DROP && submitted.is_none() {
        return Err("masking policy args missing policy info".into());
    }
    let mut p = if job.tp == CREATE {
        submitted.unwrap().clone()
    } else {
        let name = submitted.map_or(&args.PolicyName.O, |p| &p.Name.O);
        read_policies(context, &format!("policy_id={}", args.PolicyID))?
            .into_iter()
            .next()
            .ok_or_else(|| format!("[meta:8269]Unknown masking policy '{name}'"))?
    };
    if job.tp != DROP {
        bind_target(context, &mut p)?;
    }
    if reschedule(job, &p) {
        return Ok(false);
    }
    let rebind = job.schema_name != p.DBName.L
        || job.table_name != p.TableName.L
        || submitted.is_some_and(|old| old.ColumnName.L != p.ColumnName.L);
    let refresh_query = |job: &mut Job, p: &MaskingPolicyInfo| {
        if rebind
            && !job.query.is_empty()
            && let Some(sql) = rebound_query(&job.query, p)
        {
            job.query = sql;
        }
    };
    job.schema_name.clone_from(&p.DBName.L);
    job.table_name.clone_from(&p.TableName.L);
    job.table_id = p.TableID;
    if job.tp == DROP {
        refresh_query(job, &p);
        delete_policies(context, vec![p])?;
        return Ok(true);
    }
    let submitted = submitted.unwrap();
    if job.tp == CREATE {
        p.Expression = crate::persistent_modify_column::rewrite(
            &p.Expression,
            &submitted.ColumnName.O,
            &p.ColumnName.O,
            true,
            true,
        )?;
        refresh_query(job, &p);
        p.State = SchemaState::Public;
        let existing = policies_on_table(context, p.TableID)?
            .into_iter()
            .find(|old| old.Name.L == p.Name.L || old.ColumnID == p.ColumnID);
        if let Some(old) = existing {
            if old.ColumnID != p.ColumnID || old.Name.L != p.Name.L || !args.ReplaceOnExist {
                return Err(format!(
                    "[meta:8268]Masking policy '{}' already exists",
                    old.Name.O
                ));
            }
            p.ID = old.ID;
            p.Name = old.Name;
        } else {
            insert_policy(context, &mut p)?;
            job.schema_id = p.ID;
            return Ok(true);
        }
        job.schema_id = p.ID;
    } else {
        merge_alter(&mut p, submitted, args.AlterAction)?;
        refresh_query(job, &p);
    }
    update_policy(
        context,
        &p,
        &p.UpdatedAt.format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
    )?;
    Ok(true)
}

pub(crate) fn policy_step(
    context: &mut dyn JobExecutionContext,
    job: &mut Job,
) -> Result<i64, String> {
    if !mutate_policy(context, job).map_err(|err| {
        job.state = JobState::Cancelled;
        err
    })? {
        return Ok(0);
    }
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        let mut meta = TransactionMutator::new(txn);
        version = meta.gen_schema_version()?;
        meta.set_table_schema_diff(job, version)?;
        Ok(Vec::new())
    })?;
    job.state = JobState::Done;
    job.schema_state = if job.tp == astersql_meta_model::group_3::ACTION_DROP_MASKING_POLICY {
        SchemaState::None
    } else {
        SchemaState::Public
    };
    job.binlog_info
        .get_or_insert_with(Default::default)
        .schema_version = version;
    Ok(version)
}

/// Reconstruct only recognized policy statements. The serialized arguments
/// retain the submitted column until the owner has finished rescheduling.
pub(crate) fn rebound_query(sql: &str, p: &MaskingPolicyInfo) -> Option<String> {
    use astersql_parser::ast::{self, AlterTableType::*};
    let node = astersql_parser::New().ParseOneStmt(sql, "", "").ok()?;
    let ident = |s: &str| format!("`{}`", s.replace('`', "``"));
    let table = format!("{}.{}", ident(&p.DBName.O), ident(&p.TableName.O));
    let name = ident(&p.Name.O);
    let column = ident(&p.ColumnName.O);
    let restriction = if p.RestrictOps == 0 {
        "NONE".to_owned()
    } else {
        format!("({})", restrict_string(p.RestrictOps).replace(',', ", "))
    };
    let binding = |state: &ast::MaskingPolicyState| {
        let mut tail = format!("({column}) AS {}", p.Expression);
        if p.RestrictOps != 0 {
            tail.push_str(&format!(" RESTRICT ON {restriction}"));
        }
        if state.Explicit {
            tail.push_str(if state.Enabled { " ENABLE" } else { " DISABLE" });
        }
        tail
    };
    if let Some(stmt) = node.as_any().downcast_ref::<ast::CreateMaskingPolicyStmt>() {
        let replace = if stmt.OrReplace { " OR REPLACE" } else { "" };
        let missing = if stmt.IfNotExists {
            " IF NOT EXISTS"
        } else {
            ""
        };
        return Some(format!(
            "CREATE{replace} MASKING POLICY{missing} {name} ON {table} {}",
            binding(&stmt.MaskingPolicyState)
        ));
    }
    let stmt = node.as_any().downcast_ref::<ast::AlterTableStmt>()?;
    let [spec] = stmt.Specs.as_slice() else {
        return None;
    };
    let operation = match spec.Tp {
        AddMaskingPolicy => format!(
            "ADD MASKING POLICY {name} ON {}",
            binding(&spec.MaskingPolicyState)
        ),
        EnableMaskingPolicy => format!("ENABLE MASKING POLICY {name}"),
        DisableMaskingPolicy => format!("DISABLE MASKING POLICY {name}"),
        DropMaskingPolicy => format!("DROP MASKING POLICY {name}"),
        ModifyMaskingPolicyExpression => format!(
            "MODIFY MASKING POLICY {name} SET EXPRESSION = {}",
            p.Expression
        ),
        ModifyMaskingPolicyRestrictOn => {
            format!("MODIFY MASKING POLICY {name} SET RESTRICT ON {restriction}")
        }
        _ => return None,
    };
    Some(format!("ALTER TABLE {table} {operation}"))
}
