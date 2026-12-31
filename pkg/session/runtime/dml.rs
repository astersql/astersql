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

//! Relational DML storage execution, constraints, generated columns, and statistics.

use super::*;

/// Resolve only real unique arbiters. Shared by execution and read-only PG
/// extended-query planning; this does not read or mutate table rows.
pub fn pg_conflict_arbiter(
    table: &astersql_meta_model::TableInfo,
    clause: &ast::PostgreSQLConflictClause,
) -> SessionResult<(bool, astersql_meta_model::TableInfo)> {
    if (clause.Action == ast::PostgreSQLConflictAction::DoUpdate
        && (clause.Target == ast::PostgreSQLConflictTarget::Any
            || clause.UpdateAssignments.is_empty()))
        || !matches!(
            clause.Target,
            ast::PostgreSQLConflictTarget::Any
                | ast::PostgreSQLConflictTarget::Inference
                | ast::PostgreSQLConflictTarget::Constraint
        )
        || clause.Predicate.is_some()
        || (clause.Target == ast::PostgreSQLConflictTarget::Inference
            && (clause.Elements.is_empty()
                || clause.Elements.iter().any(|element| {
                    element.Expr.is_some()
                        || element.Column.is_none()
                        || element.Length != -1
                        || element.Desc
                })))
    {
        return Err(SessionError::new(
            "unsupported PostgreSQL conflict target or action",
        ));
    }
    let all_keys = clause.Target == ast::PostgreSQLConflictTarget::Any;
    let named = if clause.Target == ast::PostgreSQLConflictTarget::Constraint {
        Some(
            clause
                .Constraint
                .as_ref()
                .ok_or_else(|| SessionError::new("missing PostgreSQL constraint name"))?
                .Lookup
                .as_str(),
        )
    } else {
        None
    };
    let mut columns = clause
        .Elements
        .iter()
        .filter_map(|element| element.Column.as_ref())
        .map(|column| column.Name.L.clone())
        .collect::<Vec<_>>();
    columns.sort();
    columns.dedup();
    let mut primary = table
        .Columns
        .iter()
        .filter(|column| astersql_parser_mysql::r#type::HasPriKeyFlag(column.GetFlag()))
        .map(|column| column.Name.L.clone())
        .collect::<Vec<_>>();
    primary.sort();
    let primary_matches = (table.PKIsHandle || table.IsCommonHandle)
        && !primary.is_empty()
        && (all_keys
            || if let Some(name) = named {
                table.PostgreSQLPrimaryConstraint.as_deref() == Some(name)
            } else {
                primary == columns
            });
    let mut arbiters = table.clone();
    arbiters.Indices.retain(|index| {
        let mut indexed = index
            .Columns
            .iter()
            .map(|column| column.Name.L.clone())
            .collect::<Vec<_>>();
        indexed.sort();
        index.Unique
            && index.State == astersql_meta_model::StatePublic
            && index.ConditionExprString.is_empty()
            && !index.MVIndex
            && index
                .Columns
                .iter()
                .all(|column| column.Length == astersql_parser_types::UnspecifiedLength)
            && (all_keys
                || if let Some(name) = named {
                    index.PostgreSQLConstraintName.as_deref() == Some(name)
                } else {
                    indexed == columns
                })
    });
    if !all_keys && !primary_matches && arbiters.Indices.is_empty() {
        return Err(if named.is_some() {
            super::query::pg_union_error(
                "no unique constraint matching PostgreSQL ON CONFLICT target",
                "42704",
            )
        } else {
            super::query::pg_union_error(
                "no unique index matching PostgreSQL ON CONFLICT target",
                "42P10",
            )
        });
    }
    Ok((primary_matches, arbiters))
}

fn ignored_integer_overflow_value(
    column: &astersql_meta_model::ColumnInfo,
    literal: &str,
) -> Option<String> {
    if !astersql_parser_mysql::util::IsIntegerType(column.GetType()) {
        return None;
    }
    let value = literal.parse::<i128>().ok()?;
    let unsigned = astersql_parser_mysql::r#type::HasUnsignedFlag(column.GetFlag());
    let (minimum, maximum) = if unsigned {
        let maximum = match column.GetType() {
            astersql_parser_mysql::r#type::TypeTiny => u8::MAX as i128,
            astersql_parser_mysql::r#type::TypeShort => u16::MAX as i128,
            astersql_parser_mysql::r#type::TypeInt24 => 0x00ff_ffff,
            astersql_parser_mysql::r#type::TypeLong => u32::MAX as i128,
            _ => u64::MAX as i128,
        };
        (0, maximum)
    } else {
        match column.GetType() {
            astersql_parser_mysql::r#type::TypeTiny => (i8::MIN as i128, i8::MAX as i128),
            astersql_parser_mysql::r#type::TypeShort => (i16::MIN as i128, i16::MAX as i128),
            astersql_parser_mysql::r#type::TypeInt24 => (-0x80_0000, 0x7f_ffff),
            astersql_parser_mysql::r#type::TypeLong => (i32::MIN as i128, i32::MAX as i128),
            _ => (i64::MIN as i128, i64::MAX as i128),
        }
    };
    Some(value.clamp(minimum, maximum).to_string())
}

fn duplicate_warning_message(message: &str) -> &str {
    message.strip_prefix("[kv:1062]").unwrap_or(message)
}

fn ignored_not_null_value(column: &astersql_meta_model::ColumnInfo) -> String {
    match column.GetType() {
        astersql_parser_mysql::r#type::TypeDate => "0000-00-00".to_owned(),
        astersql_parser_mysql::r#type::TypeDatetime
        | astersql_parser_mysql::r#type::TypeTimestamp => "0000-00-00 00:00:00".to_owned(),
        astersql_parser_mysql::r#type::TypeDuration => "00:00:00".to_owned(),
        astersql_parser_mysql::r#type::TypeString
        | astersql_parser_mysql::r#type::TypeVarString
        | astersql_parser_mysql::r#type::TypeVarchar
        | astersql_parser_mysql::r#type::TypeBlob => String::new(),
        _ => "0".to_owned(),
    }
}

fn relational_dml_limit_window(
    limit: Option<&ast::Limit>,
) -> SessionResult<Option<RelationalLimitWindow>> {
    limit
        .map(|limit| {
            let count = limit
                .Count
                .as_ref()
                .map(|expression| {
                    literal(expression)?
                        .parse::<usize>()
                        .map_err(|error| session_error("parse DML LIMIT", error))
                })
                .transpose()?
                .unwrap_or(usize::MAX);
            let offset = limit
                .Offset
                .as_ref()
                .map(|expression| {
                    literal(expression)?
                        .parse::<usize>()
                        .map_err(|error| session_error("parse DML OFFSET", error))
                })
                .transpose()?
                .unwrap_or(0);
            Ok(RelationalLimitWindow { offset, count })
        })
        .transpose()
}

pub(super) fn runtime_unique_lock_key(table_id: i64, index_id: i64, values: &[String]) -> Vec<u8> {
    let mut key = b"astersql/runtime/unique/".to_vec();
    key.extend_from_slice(&table_id.to_be_bytes());
    key.extend_from_slice(&index_id.to_be_bytes());
    for value in values {
        key.extend_from_slice(&(value.len() as u64).to_be_bytes());
        key.extend_from_slice(value.as_bytes());
    }
    key
}

pub(super) fn unique_lock_keys_for_rows<'a>(
    table: &astersql_meta_model::TableInfo,
    rows: impl IntoIterator<Item = &'a HashMap<String, Option<String>>>,
) -> Vec<Vec<u8>> {
    rows.into_iter()
        .flat_map(|row| {
            table
                .Indices
                .iter()
                .filter(|index| index.Unique && index.State == astersql_meta_model::StatePublic)
                .filter_map(|index| {
                    let values = index
                        .Columns
                        .iter()
                        .map(|column| row.get(&column.Name.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>()?;
                    Some(runtime_unique_lock_key(table.ID, index.ID, &values))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

pub(super) fn primary_lock_keys_for_rows<'a>(
    table: &astersql_meta_model::TableInfo,
    rows: impl IntoIterator<Item = &'a HashMap<String, Option<String>>>,
) -> Vec<Vec<u8>> {
    let primary = table
        .Columns
        .iter()
        .filter(|column| astersql_parser_mysql::r#type::HasPriKeyFlag(column.GetFlag()))
        .collect::<Vec<_>>();
    rows.into_iter()
        .filter_map(|row| {
            let values = primary
                .iter()
                .map(|column| row.get(&column.Name.L).cloned().flatten())
                .collect::<Option<Vec<_>>>()?;
            (!values.is_empty()).then(|| runtime_unique_lock_key(table.ID, i64::MIN, &values))
        })
        .collect()
}

pub(super) fn unique_lock_keys_for_predicate(
    table: &astersql_meta_model::TableInfo,
    predicate: &ast::ExprNode,
) -> Vec<Vec<u8>> {
    let column_values = match &predicate.Kind {
        ast::ExprKind::InList {
            Expr, List, Not, ..
        } if !*Not => {
            let ast::ExprKind::Column(column) = &Expr.Kind else {
                return Vec::new();
            };
            (
                column.Name.L.as_str(),
                List.iter()
                    .filter_map(|item| literal(item).ok())
                    .collect::<Vec<_>>(),
            )
        }
        ast::ExprKind::Binary { Op, L, R } if Op == "=" || Op == "==" => match (&L.Kind, &R.Kind) {
            (ast::ExprKind::Column(column), _) => (
                column.Name.L.as_str(),
                literal(R).ok().into_iter().collect::<Vec<_>>(),
            ),
            (_, ast::ExprKind::Column(column)) => (
                column.Name.L.as_str(),
                literal(L).ok().into_iter().collect::<Vec<_>>(),
            ),
            _ => return Vec::new(),
        },
        ast::ExprKind::Binary { Op, L, R } if Op.eq_ignore_ascii_case("and") => {
            let mut keys = unique_lock_keys_for_predicate(table, L);
            keys.extend(unique_lock_keys_for_predicate(table, R));
            return keys;
        }
        _ => return Vec::new(),
    };
    let mut keys = table
        .Indices
        .iter()
        .filter(|index| {
            index.Unique
                && index.State == astersql_meta_model::StatePublic
                && index.Columns.len() == 1
                && index.Columns[0].Name.L == column_values.0
        })
        .flat_map(|index| {
            column_values.1.iter().map(|value| {
                runtime_unique_lock_key(table.ID, index.ID, std::slice::from_ref(value))
            })
        })
        .collect::<Vec<_>>();
    let primary_columns = table
        .Columns
        .iter()
        .filter(|column| astersql_parser_mysql::r#type::HasPriKeyFlag(column.GetFlag()))
        .collect::<Vec<_>>();
    if primary_columns.len() == 1 && primary_columns[0].Name.L == column_values.0 {
        keys.extend(
            column_values.1.iter().map(|value| {
                runtime_unique_lock_key(table.ID, i64::MIN, std::slice::from_ref(value))
            }),
        );
    }
    keys
}

impl ConcreteSession {
    // Preserve native diagnostics while exposing the action's PG error identity.
    fn foreign_key_error(&self, message: String, restrict: bool) -> SessionError {
        if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            super::pg_schema::namespace_error(if restrict { "23001" } else { "23503" }, &message)
        } else {
            SessionError::new(message)
        }
    }

    /// Preserve Go's transaction-context TTL counter around savepoints. Rows
    /// before any savepoint retain the existing immediate metric behavior;
    /// rows after a savepoint are held until commit so rollback-to can discard
    /// only the reverted suffix.
    fn record_ttl_insert_rows(&self, table: &astersql_meta_model::TableInfo, rows: usize) {
        if rows == 0 || !table.TTLInfo.as_ref().is_some_and(|info| info.Enable) {
            return;
        }
        let mut state = self.state.borrow_mut();
        if !state.savepoints.is_empty() {
            state.pending_ttl_insert_rows = state.pending_ttl_insert_rows.saturating_add(rows);
            return;
        }
        drop(state);
        increment_ttl_insert_rows_metric(rows);
    }

    /// 注册/持久化关系型 DML 表元数据。
    pub fn RegisterDmlTable(&self, info: astersql_meta_model::TableInfo) -> SessionResult<()> {
        if info.ID == 0 || info.Name.L.is_empty() || info.Columns.is_empty() {
            return Err(SessionError::new(
                "DML TableInfo requires ID, name and columns",
            ));
        }
        let current_database = self.current_database();
        if self
            .mdl_stats_table(&current_database, &info.Name.L)
            .is_none()
        {
            self.domain
                .ddl_create_table(&current_database, info, false)
                .map_err(|error| session_error("persist DML table metadata", error))?;
        }
        Ok(())
    }

    /// 注入下一次 DML 提交错误（测试）。
    pub fn InjectNextDmlCommitError(&self, message: impl Into<String>) {
        self.state.borrow_mut().next_dml_commit_error = Some(message.into());
    }

    /// Install the AUTO_INCREMENT IDs that a retrying statement must reuse.
    pub fn SetRetryAutoIncrementIDsForTest(&self, ids: Vec<u64>) {
        self.state.borrow_mut().retry_auto_increment_ids = ids.into();
    }

    /// 读取当前库下已注册 DML 表的全部行。
    pub fn ReadDmlRows(
        &self,
        table_name: &str,
    ) -> SessionResult<Vec<HashMap<String, Option<String>>>> {
        self.read_dml_rows_in_database(&self.current_database(), table_name)
    }

    /// 在指定库下扫描 DML 表行。
    pub(super) fn read_dml_rows_in_database(
        &self,
        database: &str,
        table_name: &str,
    ) -> SessionResult<Vec<HashMap<String, Option<String>>>> {
        let table = self
            .resolve_runtime_table(database, table_name)
            .ok_or_else(|| {
                SessionError::new(format!("unknown DML table {database}.{table_name}"))
            })?;
        let rows = self.scan_registered_table(&table)?;
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    /// 返回最近一次 DML 执行报告。
    pub fn LastDmlReport(&self) -> Option<crate::dml_runtime::DmlExecutionReport> {
        self.state.borrow().last_dml_report.clone()
    }

    /// Number of transport/TSO attempts made by the latest autocommit commit.
    pub fn LastAutocommitRetryAttempts(&self) -> usize {
        self.state.borrow().last_autocommit_retry_attempts
    }

    /// Inject an autocommit commit failure followed by `tso_failures` transient
    /// timestamp failures. Unlike process-wide failpoints, this hook cannot be
    /// consumed by another session running concurrently.
    pub fn InjectAutocommitRetryForTest(&self, tso_failures: usize) {
        self.state.borrow_mut().next_autocommit_retry_tso_failures = Some(tso_failures);
    }

    /// 在当前事务或快照上扫描已注册表。
    pub(super) fn backfill_relational_index(
        &self,
        table: &astersql_meta_model::TableInfo,
        index: &astersql_meta_model::IndexInfo,
    ) -> SessionResult<()> {
        let flags = self.dml_type_flags();
        let rows = self.scan_registered_table(table)?;
        let partial_condition = (!index.ConditionExprString.is_empty())
            .then(|| crate::dml_runtime::ParseGeneratedExpr(&index.ConditionExprString))
            .transpose()?;
        for chunk in rows.chunks(RELATIONAL_INDEX_BACKFILL_BATCH_SIZE) {
            let mut mutations = Vec::new();
            for (_, row) in chunk {
                if partial_condition
                    .as_ref()
                    .is_some_and(|condition| !row_matches_simple_where(row, condition))
                {
                    continue;
                }
                for values in relational_index_value_rows(table, index, row, flags)? {
                    let (key, value) =
                        encode_relational_index_value_row(table, index, row, flags, values)?;
                    mutations.push((key, Some(value)));
                }
            }
            self.apply_relational_mutations(
                &table.Name.L,
                "AddIndexBackfill",
                mutations,
                Vec::new(),
                chunk.len() as u64,
                0,
                0,
                0,
            )?;
        }
        Ok(())
    }

    pub(super) fn reorganize_partition_rows(
        &self,
        source: &astersql_meta_model::TableInfo,
        target: &astersql_meta_model::TableInfo,
        rows: &[RelationalRow],
    ) -> SessionResult<()> {
        let flags = self.dml_type_flags();
        let mut mutations = Vec::new();
        let mut moved = 0_u64;
        for (_, row) in rows {
            let (source_key, _) = encode_relational_row(source, row, flags)?;
            let (target_key, target_value) = encode_relational_row(target, row, flags)?;
            if source_key.0 == target_key.0 {
                continue;
            }
            mutations.push((source_key, None));
            mutations.extend(relational_index_mutations(source, Some(row), None, flags)?);
            mutations.push((target_key, Some(target_value)));
            mutations.extend(relational_index_mutations(target, None, Some(row), flags)?);
            moved += 1;
        }
        if mutations.is_empty() {
            return Ok(());
        }
        self.apply_relational_mutations(
            &target.Name.L,
            "ReorganizePartition",
            mutations,
            unique_lock_keys_for_rows(target, rows.iter().map(|(_, row)| row)),
            moved,
            0,
            0,
            0,
        )
    }

    pub(super) fn clear_temporary_table_data(
        &self,
        table: &astersql_meta_model::TableInfo,
        operator: &str,
    ) -> SessionResult<()> {
        let flags = self.dml_type_flags();
        let rows = self.scan_registered_table(table)?;
        let mut mutations = Vec::new();
        for (_, row) in &rows {
            let (key, _) = encode_relational_row(table, row, flags)?;
            mutations.push((key, None));
            mutations.extend(relational_index_mutations(table, Some(row), None, flags)?);
        }
        self.apply_relational_mutations(
            &table.Name.L,
            operator,
            mutations,
            unique_lock_keys_for_rows(table, rows.iter().map(|(_, row)| row)),
            rows.len() as u64,
            0,
            0,
            0,
        )
    }

    /// Remove a local temporary table's rows and secondary index keys before
    /// its session catalog entry is forgotten. The enclosing DROP TABLE has
    /// already crossed the DDL implicit-commit boundary.
    pub(super) fn clear_local_temporary_table_data(
        &self,
        table: &astersql_meta_model::TableInfo,
    ) -> SessionResult<()> {
        self.clear_temporary_table_data(table, "DropTemporaryTable")
    }

    pub(super) fn record_transaction_related_table(&self, table: &astersql_meta_model::TableInfo) {
        let mut state = self.state.borrow_mut();
        if state.transaction.is_some() && table.TempTableType == astersql_meta_model::TempTableNone
        {
            state.transaction_related_table_ids.insert(table.ID);
        }
    }

    pub(super) fn record_transaction_locking_table(&self, table: &astersql_meta_model::TableInfo) {
        self.record_transaction_related_table(table);
        let mut state = self.state.borrow_mut();
        if state.transaction.is_some() && table.TempTableType == astersql_meta_model::TempTableNone
        {
            state.transaction_locking_table_ids.insert(table.ID);
        }
    }

    fn record_transaction_table_write(&self, table: &astersql_meta_model::TableInfo) {
        self.record_transaction_related_table(table);
        let mut state = self.state.borrow_mut();
        if state.transaction.is_some()
            && table.TempTableType == astersql_meta_model::TempTableGlobal
        {
            state
                .global_temporary_tables_in_transaction
                .insert(table.ID, table.clone());
        }
    }

    /// Validate child references and apply TiDB's FK check-key locking:
    /// pessimistic transactions hold compatible shared locks on parent rows,
    /// while optimistic transactions stage the checked parent keys so reverse
    /// reference order is detected as a write conflict during prewrite.
    fn validate_and_lock_foreign_keys(
        &self,
        child: &astersql_meta_model::TableInfo,
        rows: &[HashMap<String, Option<String>>],
        pending_parent_rows: &[HashMap<String, Option<String>>],
    ) -> SessionResult<()> {
        let (checks_enabled, shared_lock_checks, explicit, pessimistic, explicit_optimistic) = {
            let state = self.state.borrow();
            (
                state.foreign_key_checks,
                state.foreign_key_check_in_shared_lock,
                state.transaction.is_some(),
                state.transaction_pessimistic,
                state.transaction_explicit_optimistic,
            )
        };
        if !checks_enabled || child.ForeignKeys.is_empty() {
            return Ok(());
        }
        let current_database = self.current_database();
        let flags = self.dml_type_flags();
        let domain_id = Arc::as_ptr(&self.domain) as usize;
        let mut checked = Vec::<(kv::Key, Vec<u8>)>::new();
        for foreign_key in &child.ForeignKeys {
            let database = if foreign_key.RefSchema.L.is_empty() {
                current_database.as_str()
            } else {
                foreign_key.RefSchema.L.as_str()
            };
            let parent = self
                .mdl_stats_table(database, &foreign_key.RefTable.L)
                .map(|(_, table)| table)
                .ok_or_else(|| {
                    SessionError::new(format!(
                        "referenced table {}.{} does not exist",
                        database, foreign_key.RefTable.O
                    ))
                })?;
            self.record_transaction_related_table(&parent);
            let parent_rows = self.scan_latest_with_transaction_overlay(&parent)?;
            let parent_rows_by_values = parent_rows
                .iter()
                .enumerate()
                .filter_map(|(index, (_, parent_row))| {
                    foreign_key
                        .RefCols
                        .iter()
                        .map(|column| parent_row.get(&column.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>()
                        .map(|values| (values, index))
                })
                .collect::<HashMap<_, _>>();
            for child_row in rows {
                let child_values = foreign_key
                    .Cols
                    .iter()
                    .map(|column| child_row.get(&column.L).cloned().flatten())
                    .collect::<Option<Vec<_>>>();
                let Some(child_values) = child_values else {
                    // SQL foreign keys do not check tuples containing NULL.
                    continue;
                };
                // A self-referencing multi-row DML statement can satisfy a
                // child row from another row staged by the same statement (or
                // from the row itself). Those rows are not visible in the KV
                // snapshot until statement commit, so include the statement
                // overlay before probing committed parent rows.
                let staged_parent_exists = parent.ID == child.ID
                    && pending_parent_rows.iter().chain(rows).any(|parent_row| {
                        let parent_values = foreign_key
                            .RefCols
                            .iter()
                            .map(|column| parent_row.get(&column.L).cloned().flatten())
                            .collect::<Option<Vec<_>>>();
                        parent_values.as_ref() == Some(&child_values)
                    });
                if staged_parent_exists {
                    continue;
                }
                let Some(parent_row) = parent_rows_by_values
                    .get(&child_values)
                    .and_then(|index| parent_rows.get(*index))
                    .map(|(_, row)| row)
                else {
                    return Err(self.foreign_key_error(format!(
                        "[kv:1452]Cannot add or update a child row: a foreign key constraint fails \
                         (`{}`.`{}`, CONSTRAINT `{}` FOREIGN KEY)",
                        current_database, child.Name.O, foreign_key.Name.O
                    ), false));
                };
                checked.push(encode_relational_row(&parent, parent_row, flags)?);
            }
        }
        checked.sort_by(|left, right| left.0.0.cmp(&right.0.0));
        checked.dedup_by(|left, right| left.0 == right.0);
        let runtime_keys = checked
            .iter()
            .map(|(key, _)| RuntimeRowLockKey {
                domain_id,
                key: key.0.clone(),
            })
            .collect::<Vec<_>>();
        if explicit && pessimistic && self.state.borrow().adapter_dml_defer_fk_locks {
            self.WithSessionVars(|vars| {
                for key in &runtime_keys {
                    vars.TxnCtx
                        .AddUnchangedKeyForLock(&key.key, shared_lock_checks);
                }
            });
        } else if explicit && !explicit_optimistic {
            if shared_lock_checks {
                self.acquire_shared_row_locks(runtime_keys)?;
            } else {
                self.acquire_row_locks(runtime_keys, false, None, false)?;
            }
        } else if explicit && !pessimistic {
            // Optimistic transactions must not take a runtime row lock. Keep
            // the exact parent keys read by the FK check so prewrite can
            // compare them with the latest snapshot and report a write
            // conflict if another transaction deletes or updates the parent.
            let mut state = self.state.borrow_mut();
            for (key, _) in checked {
                state.optimistic_fk_check_keys.insert(key.0);
            }
        } else {
            // Before shared FK locks were introduced TiDB protected checked
            // parent keys with ordinary exclusive DML locks. Preserve that
            // behavior for the default OFF setting and autocommit statements.
            self.acquire_row_locks(runtime_keys, false, None, false)?;
        }
        Ok(())
    }

    /// Execute the autocommit retry state machine used by statement commit.
    /// A mock commit failure forces a fresh timestamp; transient timestamp
    /// failures are retried until the injection reports recovery.
    pub(super) fn run_autocommit_commit_retry(
        &self,
        injected_tso_failures: Option<usize>,
    ) -> SessionResult<usize> {
        if let Some(tso_failures) = injected_tso_failures {
            let mut attempts = 2;
            for _ in 0..tso_failures {
                self.sql_killer
                    .HandleSignal()
                    .map_err(|error| session_error("autocommit retry interrupted", error))?;
                attempts += 1;
            }
            return Ok(attempts);
        }
        if !astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/session/mockCommitError",
        ) {
            return Ok(1);
        }
        let mut attempts = 2;
        loop {
            self.sql_killer
                .HandleSignal()
                .map_err(|error| session_error("autocommit retry interrupted", error))?;
            if !astersql_testkit_testfailpoint::eval_bool("tikvclient/mockGetTSErrorInRetry") {
                break;
            }
            attempts += 1;
        }
        Ok(attempts)
    }

    /// 将关系型变更应用到事务。
    pub(super) fn apply_relational_mutations(
        &self,
        table: &str,
        operator: &str,
        mutations: Vec<(kv::Key, Option<Vec<u8>>)>,
        extra_lock_keys: Vec<Vec<u8>>,
        affected_rows: u64,
        last_insert_id: u64,
        alloc_count: u64,
        rebase_count: u64,
    ) -> SessionResult<()> {
        self.apply_relational_mutations_with_autocommit(
            table,
            operator,
            mutations,
            extra_lock_keys,
            affected_rows,
            last_insert_id,
            alloc_count,
            rebase_count,
            None,
        )
    }

    /// Go `tables.Index.Delete` checks the owner encoded in a distinct global
    /// index value before deleting it during backfill. The row mutation carries
    /// the physical partition ID that a bare record handle lacks.
    fn global_unique_index_delete_matches_owner(
        schema: &dyn astersql_infoschema::InfoSchema,
        transaction: &mut dyn kv::Transaction,
        key: &kv::Key,
        record_handles: &[(i64, Box<dyn kv::Handle>)],
    ) -> SessionResult<bool> {
        if astersql_tablecodec::IsRecordKey(&key.0)
            || !astersql_tablecodec::IsIndexKey(&key.0)
            || astersql_tablecodec::IsTempIndexKey(&key.0)
        {
            return Ok(true);
        }
        let table_id =
            astersql_tablecodec::DecodeTableID(astersql_tablecodec::kv::Key(key.0.clone()));
        let Some(table) = schema.TableByID(table_id) else {
            return Ok(true);
        };
        let table = table
            .ModelMeta()
            .map_err(|error| session_error("read global index delete metadata", error))?;
        let index_id =
            astersql_tablecodec::DecodeIndexID(astersql_tablecodec::kv::Key(key.0.clone()))
                .map_err(|error| session_error("decode global index delete key", error))?;
        let Some(index) = table.Indices.iter().find(|index| index.ID == index_id) else {
            return Ok(true);
        };
        if !index.Global
            || !index.Unique
            || index.BackfillState == astersql_meta_model::BackfillStateInapplicable
        {
            return Ok(true);
        }

        // Unique indexes containing NULL append the handle to the key and do
        // not use the distinct-value delete guard.
        let mut suffix =
            key.0[astersql_tablecodec::prefixLen + astersql_tablecodec::idLen..].to_vec();
        for _ in 0..index.Columns.len() {
            let (_, remain) = astersql_tablecodec::codec::CutOne(suffix)
                .map_err(|error| session_error("decode global index columns", error))?;
            suffix = remain;
        }
        if !suffix.is_empty() {
            return Ok(true);
        }

        let current = match transaction.Get(&kv::Context::default(), key.clone(), &[]) {
            Ok(value) => value,
            Err(error) if kv::IsErrNotFound(&error) => return Ok(true),
            Err(error) => {
                return Err(session_kv_error(
                    "read global unique index delete owner",
                    error,
                ));
            }
        };
        let indexed = astersql_tablecodec::DecodeHandleInIndexValue(current.Value)
            .map_err(|error| session_error("decode global unique index delete owner", error))?
            .ok_or_else(|| SessionError::new("global unique index value has no row handle"))?;
        let partition = table.GetPartitionInfo();
        Ok(record_handles.iter().any(|(physical_id, handle)| {
            let belongs_to_table = *physical_id == table.ID
                || partition.is_some_and(|partition| {
                    partition
                        .Definitions
                        .iter()
                        .any(|definition| definition.ID == *physical_id)
                });
            belongs_to_table
                && astersql_table_tables::index::global_index_delete_handle(
                    true,
                    *physical_id,
                    handle.Copy(),
                )
                .Equal(indexed.as_ref())
        }))
    }

    fn apply_relational_mutations_with_autocommit(
        &self,
        table: &str,
        operator: &str,
        mutations: Vec<(kv::Key, Option<Vec<u8>>)>,
        extra_lock_keys: Vec<Vec<u8>>,
        affected_rows: u64,
        last_insert_id: u64,
        alloc_count: u64,
        rebase_count: u64,
        autocommit_transaction: Option<Box<dyn kv::Transaction>>,
    ) -> SessionResult<()> {
        // Pin the schema used by these mutations before any commit pause. The
        // commit check must run regardless of whether a failpoint is enabled.
        let start_schema = self.domain.info_schema();
        let record_handles = mutations
            .iter()
            .filter(|(key, _)| astersql_tablecodec::IsRecordKey(&key.0))
            .map(|(key, _)| {
                astersql_tablecodec::DecodeRecordKey(astersql_tablecodec::kv::Key(key.0.clone()))
                    .map_err(|error| session_error("decode relational mutation row handle", error))
            })
            .collect::<SessionResult<Vec<_>>>()?;
        let mut mlog_stats =
            BTreeMap::<i64, (astersql_statistics_handle::StatsTableKey, i64)>::new();
        for (key, value) in &mutations {
            if !astersql_tablecodec::IsRecordKey(&key.0) {
                continue;
            }
            let table_id =
                astersql_tablecodec::DecodeTableID(astersql_tablecodec::kv::Key(key.0.clone()));
            let Some(log_table) = start_schema.TableByID(table_id) else {
                continue;
            };
            let log_meta = log_table
                .ModelMeta()
                .map_err(|error| session_error("read MLog statistics metadata", error))?;
            if log_meta.MaterializedViewLog.is_none() || log_meta.Name.L.eq_ignore_ascii_case(table)
            {
                continue;
            }
            let database =
                astersql_infoschema::SchemaByTable(start_schema.as_ref(), log_table.Meta())
                    .ok_or_else(|| SessionError::new("MLog statistics schema is missing"))?;
            let entry = mlog_stats.entry(table_id).or_insert_with(|| {
                (
                    astersql_statistics_handle::StatsTableKey::new(
                        &database.name.lower,
                        &log_meta.Name.L,
                        table_id,
                    ),
                    0,
                )
            });
            entry.1 += if value.is_some() { 1 } else { -1 };
        }
        let mut write_keys = mutations.len() as u64;
        let mut write_bytes = mutations
            .iter()
            .map(|(key, value)| {
                key.0.len() as u64 + value.as_ref().map_or(0, |value| value.len() as u64) + 16
            })
            .sum::<u64>();
        let entry_limit = self.state.borrow().txn_entry_size_limit;
        if mutations
            .iter()
            .map(|(key, value)| key.0.len() + value.as_ref().map_or(0, Vec::len))
            .max()
            .is_some_and(|entry_size| entry_size > entry_limit)
        {
            return Err(SessionError::new(format!(
                "[kv:8025]entry too large, the max entry size is {entry_limit}"
            )));
        }
        let domain_id = Arc::as_ptr(&self.domain) as usize;
        let mutation_runtime_keys = mutations
            .iter()
            .map(|(key, _)| RuntimeRowLockKey {
                domain_id,
                key: key.0.clone(),
            })
            .chain(
                extra_lock_keys
                    .iter()
                    .cloned()
                    .map(|key| RuntimeRowLockKey { domain_id, key }),
            )
            .collect::<Vec<_>>();
        let explicit_transaction = self.state.borrow().transaction.is_some();
        let conflict_context = self
            .mdl_stats_table(&self.current_database(), table)
            .and_then(|(_, info)| {
                mutations.iter().find_map(|(key, _)| {
                    if !astersql_tablecodec::IsRecordKey(&key.0) {
                        return None;
                    }
                    let (_, handle) = astersql_tablecodec::DecodeRecordKey(
                        astersql_tablecodec::kv::Key(key.0.clone()),
                    )
                    .ok()?;
                    let handle = if handle.IsInt() {
                        handle.IntValue().to_string()
                    } else {
                        let (_, datum) =
                            astersql_tablecodec::codec::DecodeOne(&handle.EncodedCol(0)).ok()?;
                        let value = datum.ToString().ok()?;
                        format!("{{{value}}}")
                    };
                    Some((info.Name.L.clone(), handle))
                })
            });
        let should_lock = !explicit_transaction || {
            let state = self.state.borrow();
            state.transaction_pessimistic && state.constraint_check_in_place_pessimistic
        };
        if should_lock {
            self.acquire_row_locks(
                mutations
                    .iter()
                    .map(|(key, _)| RuntimeRowLockKey {
                        domain_id,
                        key: key.0.clone(),
                    })
                    .chain(
                        extra_lock_keys
                            .into_iter()
                            .map(|key| RuntimeRowLockKey { domain_id, key }),
                    )
                    .collect(),
                false,
                None,
                false,
            )?;
        }
        let mut state = self.state.borrow_mut();
        let mut committed = false;
        let mut commit_wait = std::time::Duration::ZERO;
        let mut skipped_mutation_keys = HashSet::<Vec<u8>>::new();
        if let Some(transaction) = state.transaction.as_mut() {
            for (key, value) in mutations {
                match value {
                    Some(value) => {
                        let value = super::modify_column_backfill::temporary_value(
                            transaction.as_mut(),
                            &key,
                            value,
                        )
                        .map_err(|error| {
                            session_kv_error("merge temporary index history", error)
                        })?;
                        transaction.Set(key, value)
                    }
                    None => {
                        if !Self::global_unique_index_delete_matches_owner(
                            start_schema.as_ref(),
                            transaction.as_mut(),
                            &key,
                            &record_handles,
                        )? {
                            write_keys = write_keys.saturating_sub(1);
                            write_bytes = write_bytes.saturating_sub(key.0.len() as u64 + 16);
                            skipped_mutation_keys.insert(key.0.clone());
                            continue;
                        }
                        transaction.Delete(key)
                    }
                }
                .map_err(|error| session_kv_error("apply relational transaction DML", error))?;
            }
            state.txn_mem_buffer_keys = state.txn_mem_buffer_keys.saturating_add(write_keys);
            state.txn_mem_buffer_bytes = state.txn_mem_buffer_bytes.saturating_add(write_bytes);
            state.transaction_write_keys.extend(
                mutation_runtime_keys
                    .iter()
                    .filter(|key| !skipped_mutation_keys.contains(&key.key))
                    .cloned(),
            );
            if state.transaction_conflict_context.is_none() {
                state.transaction_conflict_context = conflict_context;
            }
        } else {
            let injected_commit_error = state.next_dml_commit_error.take();
            let mut transaction = match autocommit_transaction {
                Some(transaction) => transaction,
                None => self
                    .domain
                    .storage()
                    .with_storage(|store| store.Begin(&[]))
                    .map_err(|error| session_error("begin relational autocommit", error))?,
            };
            transaction.SetOption(
                kv::EnableAsyncCommit,
                Some(Box::new(state.enable_async_commit)),
            );
            transaction.SetOption(kv::Enable1PC, Some(Box::new(state.enable_1pc)));
            transaction.SetOption(
                kv::Pessimistic,
                Some(Box::new(
                    !state.in_restricted_sql
                        && astersql_config::get_global_config()
                            .pessimistic_txn
                            .pessimistic_auto_commit
                            .load(),
                )),
            );
            state.statement_txn_start_ts = transaction.StartTS();
            state.last_observed_store_ts = transaction.StartTS();
            for (key, value) in mutations {
                let result = match value {
                    Some(value) => {
                        let value = super::modify_column_backfill::temporary_value(
                            transaction.as_mut(),
                            &key,
                            value,
                        )
                        .map_err(|error| {
                            session_kv_error("merge temporary index history", error)
                        })?;
                        transaction.Set(key, value)
                    }
                    None => match Self::global_unique_index_delete_matches_owner(
                        start_schema.as_ref(),
                        transaction.as_mut(),
                        &key,
                        &record_handles,
                    ) {
                        Ok(true) => transaction.Delete(key),
                        Ok(false) => {
                            write_keys = write_keys.saturating_sub(1);
                            write_bytes = write_bytes.saturating_sub(key.0.len() as u64 + 16);
                            skipped_mutation_keys.insert(key.0.clone());
                            continue;
                        }
                        Err(error) => {
                            let _ = transaction.Rollback();
                            drop(state);
                            self.release_all_row_locks();
                            return Err(error);
                        }
                    },
                };
                if let Err(error) = result {
                    let _ = transaction.Rollback();
                    drop(state);
                    self.release_all_row_locks();
                    return Err(session_error("apply relational autocommit DML", error));
                }
            }
            let digest = state.current_statement_digest.clone();
            RUNTIME_TXN_INFOS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    self.row_lock_owner,
                    RuntimeTxnInfo {
                        related_table_ids: state.transaction_related_table_ids.clone(),
                        domain_id: Arc::as_ptr(&self.domain) as usize,
                        start_ts: transaction.StartTS(),
                        current_sql_digest: digest.clone(),
                        state: "Committing".to_owned(),
                        waiting_start_time: None,
                        mem_buffer_keys: write_keys,
                        mem_buffer_bytes: write_bytes,
                        session_id: self.connection_id(),
                        database: state.current_database.clone(),
                        all_sql_digests: vec![digest],
                    },
                );
            let _txn_info_guard = RuntimeTxnInfoGuard {
                owner: self.row_lock_owner,
            };
            astersql_testkit_testfailpoint::inject("tikvclient/beforePrewrite");
            if let Some(message) = injected_commit_error {
                transaction.Rollback().map_err(|error| {
                    session_error("rollback injected relational failure", error)
                })?;
                drop(state);
                self.release_all_row_locks();
                return Err(SessionError::new(message));
            }
            let injected_tso_failures = state.next_autocommit_retry_tso_failures.take();
            state.last_autocommit_retry_attempts =
                self.run_autocommit_commit_retry(injected_tso_failures)?;
            astersql_testkit_testfailpoint::inject("tikvclient/asyncCommitDoNothing");
            let written_keys = mutation_runtime_keys
                .iter()
                .filter(|key| !skipped_mutation_keys.contains(&key.key))
                .cloned()
                .collect::<HashSet<_>>();
            let related_table_ids = written_keys
                .iter()
                .map(|key| {
                    astersql_tablecodec::DecodeTableID(astersql_tablecodec::kv::Key(
                        key.key.clone(),
                    ))
                })
                .collect::<HashSet<_>>();
            let skipped = self.session_vars.GetSkippedMDLTableIDs();
            if !skipped.is_empty() {
                transaction.SetOption(kv::EnableAsyncCommit, Some(Box::new(false)));
                transaction.SetOption(kv::Enable1PC, Some(Box::new(false)));
                if let Some(validator) = self.schema_validator.borrow().clone() {
                    let mut ids = related_table_ids.clone();
                    ids.extend(skipped.iter().copied());
                    let checker = super::schema_validation::checker(
                        validator,
                        start_schema.SchemaMetaVersion(),
                        ids.into_iter().collect(),
                        astersql_sessionctx_vardef::IsMDLEnabled(),
                        skipped,
                    );
                    transaction.SetOption(kv::SchemaChecker, Some(Box::new(checker)));
                }
            }
            let schema_check = self.transaction_schema_changed(
                &start_schema,
                &related_table_ids,
                &written_keys,
                &HashSet::new(),
            );
            if !matches!(schema_check, Ok(false)) {
                let rollback = transaction.Rollback();
                drop(state);
                self.release_all_row_locks();
                rollback
                    .map_err(|error| session_error("rollback changed autocommit schema", error))?;
                schema_check?;
                return Err(SessionError::new(
                    "[domain:8028]Information schema is changed during the execution of the statement [try again later]",
                ));
            }
            // This is deliberately immediately before Commit rather than before
            // statement execution.  An administrator can enable read-only mode
            // while a long autocommit statement is already running; Go rejects
            // that write at its commit boundary and rolls its temporary txn back.
            if runtime_read_only_mode_enabled()
                && !self.can_bypass_restricted_read_only(state.in_restricted_sql)
            {
                transaction.Rollback().map_err(|error| {
                    session_error("rollback read-only autocommit transaction", error)
                })?;
                drop(state);
                self.release_all_row_locks();
                return Err(runtime_read_only_mode_error());
            }
            let _cache_leases = self.cached_table_write_leases(
                transaction.as_mut(),
                related_table_ids.iter().copied(),
            )?;
            let commit_started = std::time::Instant::now();
            if let Err(error) = transaction.Commit(&kv::Context::default()) {
                drop(state);
                self.release_all_row_locks();
                return Err(session_error("commit relational autocommit DML", error));
            }
            let store_commit_ts = transaction.CommitTS();
            state.last_observed_store_ts = store_commit_ts;
            state.tso_catalog_versions.insert(
                store_commit_ts,
                self.domain.stats_context().catalog_version(),
            );
            state
                .tso_wall_times
                .push((SystemTime::now(), store_commit_ts));
            let epoch = NEXT_RUNTIME_COMMIT_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
            let mut epochs = RUNTIME_KEY_COMMIT_EPOCHS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for key in &mutation_runtime_keys {
                epochs.insert(key.clone(), epoch);
            }
            state.last_commit_ts = astersql_testkit_testfailpoint::eval_string(
                "github.com/pingcap/tidb/pkg/session/mockFutureCommitTS",
            )
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(store_commit_ts);
            commit_wait = commit_started.elapsed();
            committed = true;
        }
        state.last_dml_report = Some(crate::dml_runtime::DmlExecutionReport {
            Operator: operator.to_owned(),
            Table: table.to_owned(),
            AffectedRows: affected_rows,
            LastInsertID: last_insert_id,
            WriteKeys: write_keys,
            PrewriteKeys: write_keys,
            Committed: committed,
            CommitWait: commit_wait,
            AllocCount: alloc_count,
            RebaseCount: rebase_count,
            InsertTotalTime: std::time::Duration::ZERO,
            InsertPrepareTime: std::time::Duration::ZERO,
            CheckInsertTime: std::time::Duration::ZERO,
            InsertPrefetchTime: std::time::Duration::ZERO,
            ForeignKeyCheckTime: std::time::Duration::ZERO,
            HasInsertRuntimeStats: false,
            HasForeignKeyChecks: false,
        });
        drop(state);
        for (_, (key, delta)) in mlog_stats {
            if delta != 0 {
                self.record_stats_delta(key, delta, delta.abs())?;
            }
        }
        if !explicit_transaction {
            self.release_all_row_locks();
        }
        Ok(())
    }

    /// 计算行对应的物理表 ID（含分区）。
    pub(super) fn row_physical_id(
        table: &astersql_meta_model::TableInfo,
        row: &HashMap<String, Option<String>>,
    ) -> i64 {
        astersql_table_tables::canonical_partition::CanonicalPartitionedTable::new(
            table,
            astersql_tablecodec::collate::NewCollationEnabled(),
        )
        .locate(row, partition_expression_value)
    }

    fn insert_exchange_partition_target(
        &self,
        table: &astersql_meta_model::TableInfo,
    ) -> SessionResult<Option<(Arc<astersql_meta_model::TableInfo>, i64)>> {
        let Some(exchange) = table
            .ExchangePartitionInfo
            .as_ref()
            .filter(|_| table.GetPartitionInfo().is_none())
        else {
            return Ok(None);
        };
        let partitioned = self
            .domain
            .info_schema()
            .TableByID(exchange.ExchangePartitionTableID)
            .ok_or_else(|| SessionError::new("exchange partition process table by id failed"))?
            .ModelMeta()
            .map_err(|error| session_error("resolve exchange partition table", error))?;
        if partitioned.GetPartitionInfo().is_none() {
            return Err(SessionError::new(
                "exchange partition process assert table partition failed",
            ));
        }
        Ok(Some((partitioned, exchange.ExchangePartitionDefID)))
    }

    fn check_insert_row_for_exchange_partition(
        partitioned: &astersql_meta_model::TableInfo,
        exchange_partition_id: i64,
        standalone_id: i64,
        row: &HashMap<String, Option<String>>,
    ) -> SessionResult<()> {
        let partition_id = Self::row_physical_id(partitioned, row);
        if partition_id == partitioned.ID {
            let value = Self::unmatched_range_partition_value(partitioned, row)
                .map_or_else(|| "from column_list".to_owned(), |value| value.to_string());
            return Err(session_kv_error(
                "exchange partition",
                astersql_table::ErrNoPartitionForGivenValue.GenWithStackByArgs(&[value.into()]),
            ));
        }
        if partition_id != exchange_partition_id && partition_id != standalone_id {
            return Err(session_kv_error(
                "exchange partition",
                astersql_table::ErrRowDoesNotMatchGivenPartitionSet.GenWithStackByArgs(&[]),
            ));
        }
        if astersql_sessionctx_vardef::EnableCheckConstraint.Load() {
            for constraint in partitioned.Constraints.iter().filter(|constraint| {
                constraint.Enforced
                    && !matches!(
                        constraint.State,
                        astersql_meta_model::StateDeleteOnly
                            | astersql_meta_model::StateDeleteReorganization
                    )
            }) {
                let expression = crate::dml_runtime::ParseGeneratedExpr(&constraint.ExprString)?;
                let value = crate::dml_runtime::EvalExpr(&expression, row, None)?;
                if relational_truth(value.as_deref()) == Some(false) {
                    return Err(session_kv_error(
                        "exchange partition",
                        astersql_table::ErrCheckConstraintViolated
                            .GenWithStackByArgs(&[constraint.Name.O.clone().into()]),
                    ));
                }
            }
        }
        Ok(())
    }

    fn unmatched_range_partition_value(
        table: &astersql_meta_model::TableInfo,
        row: &HashMap<String, Option<String>>,
    ) -> Option<i64> {
        let partition = table.GetPartitionInfo()?;
        if partition.Type != astersql_meta_model::ast::model::PartitionTypeRange {
            return None;
        }
        let expression = if partition.Expr.is_empty() {
            partition.Columns.first()?.L.clone()
        } else {
            partition.Expr.replace('`', "").to_lowercase()
        };
        let value = partition_expression_value(&expression, row)?;
        let router = astersql_table_tables::canonical_partition::CanonicalPartitionedTable::new(
            table,
            astersql_tablecodec::collate::NewCollationEnabled(),
        );
        let matched = partition.Definitions.iter().any(|definition| {
            if partition.Columns.is_empty() {
                definition.LessThan.first().is_none_or(|upper| {
                    upper.eq_ignore_ascii_case("maxvalue")
                        || value < upper.parse::<i64>().unwrap_or(i64::MAX)
                })
            } else {
                router.range_columns_row_is_below(row, &partition.Columns, &definition.LessThan)
            }
        });
        (!matched).then_some(value)
    }

    fn unmatched_list_partition_warning(
        table: &astersql_meta_model::TableInfo,
        row: &HashMap<String, Option<String>>,
    ) -> Option<String> {
        let partition = table.GetPartitionInfo()?;
        if partition.Type != astersql_meta_model::ast::model::PartitionTypeList {
            return None;
        }
        let router = astersql_table_tables::canonical_partition::CanonicalPartitionedTable::new(
            table,
            astersql_tablecodec::collate::NewCollationEnabled(),
        );
        if !partition.Columns.is_empty() {
            let matched = partition.Definitions.iter().any(|definition| {
                definition.InValues.iter().any(|values| {
                    values.len() == partition.Columns.len()
                        && partition
                            .Columns
                            .iter()
                            .zip(values)
                            .all(|(column, configured)| {
                                router.list_value_matches(
                                    row.get(&column.L)
                                        .and_then(Option::as_ref)
                                        .map(String::as_str),
                                    configured,
                                    table
                                        .Columns
                                        .iter()
                                        .find(|info| info.Name.L == column.L)
                                        .map(|info| info.FieldType.GetCollate()),
                                )
                            })
                })
            });
            return (!matched)
                .then(|| "Table has no partition for value from column_list".to_owned());
        }
        let expression = partition.Expr.replace('`', "").to_lowercase();
        let value = partition_expression_value(&expression, row)?;
        let value_text = value.to_string();
        let matched = partition.Definitions.iter().any(|definition| {
            definition.InValues.iter().any(|values| {
                values.len() == 1 && router.list_value_matches(Some(&value_text), &values[0], None)
            })
        });
        (!matched).then(|| format!("Table has no partition for value {value}"))
    }

    /// 记录关系变更引起的统计增量。
    fn record_relational_stats(
        &self,
        table_name: &str,
        table: &astersql_meta_model::TableInfo,
        before: &[HashMap<String, Option<String>>],
        after: &[HashMap<String, Option<String>>],
    ) -> SessionResult<()> {
        let current_database = self.current_database();
        let Some((key, _)) = self.mdl_stats_table(&current_database, table_name) else {
            return Ok(());
        };
        let flags = self.dml_type_flags();
        let encode_rows = |rows: &[HashMap<String, Option<String>>]| {
            rows.iter()
                .map(|row| {
                    let (storage_key, encoded) = encode_relational_row(table, row, flags)?;
                    Ok((storage_key.0, (row.clone(), encoded)))
                })
                .collect::<SessionResult<BTreeMap<_, _>>>()
        };
        let before = encode_rows(before)?;
        let after = encode_rows(after)?;
        let mut deltas = BTreeMap::<i64, (i64, i64)>::new();
        for (storage_key, (old_row, old_value)) in &before {
            match after.get(storage_key) {
                None => {
                    let delta = deltas
                        .entry(Self::row_physical_id(table, old_row))
                        .or_default();
                    delta.0 = delta.0.saturating_sub(1);
                    delta.1 = delta.1.saturating_add(1);
                }
                Some((new_row, new_value)) if new_value != old_value => {
                    let old_id = Self::row_physical_id(table, old_row);
                    let new_id = Self::row_physical_id(table, new_row);
                    if old_id == new_id {
                        deltas.entry(new_id).or_default().1 += 1;
                    } else {
                        let old_delta = deltas.entry(old_id).or_default();
                        old_delta.0 -= 1;
                        old_delta.1 += 1;
                        let new_delta = deltas.entry(new_id).or_default();
                        new_delta.0 += 1;
                        new_delta.1 += 1;
                    }
                }
                _ => {}
            }
        }
        for (storage_key, (new_row, _)) in &after {
            if !before.contains_key(storage_key) {
                let delta = deltas
                    .entry(Self::row_physical_id(table, new_row))
                    .or_default();
                delta.0 = delta.0.saturating_add(1);
                delta.1 = delta.1.saturating_add(1);
            }
        }
        for (physical_id, (row_delta, modified_rows)) in deltas {
            let mut physical_key = key.clone();
            physical_key.table_id = physical_id;
            self.record_stats_delta(physical_key, row_delta, modified_rows)?;
        }
        Ok(())
    }

    /// 累计统计 delta。
    fn record_stats_delta(
        &self,
        key: astersql_statistics_handle::StatsTableKey,
        row_delta: i64,
        modified_rows: i64,
    ) -> SessionResult<()> {
        let mut state = self.state.borrow_mut();
        if state.transaction.is_some() {
            let entry = state
                .pending_stats_deltas
                .entry(key.table_id)
                .or_insert((key, 0, 0));
            entry.1 = entry.1.saturating_add(row_delta);
            entry.2 = entry.2.saturating_add(modified_rows);
            return Ok(());
        }
        drop(state);
        if let Some(collector) = self.internal_collectors.borrow().stats.as_ref() {
            collector.update(key.table_id, row_delta, modified_rows);
            self.domain.flush_internal_session_stats();
            return Ok(());
        }
        self.domain
            .record_stats_mutation(&key, row_delta, modified_rows)
            .map_err(|error| session_error("record committed statistics delta", error))
    }

    /// 刷出挂起的统计增量到 Domain。
    pub(super) fn flush_pending_stats_deltas(&self) {
        let deltas = std::mem::take(&mut self.state.borrow_mut().pending_stats_deltas);
        if let Some(collector) = self.internal_collectors.borrow().stats.as_ref() {
            for (key, row_delta, modified_rows) in deltas.into_values() {
                collector.update(key.table_id, row_delta, modified_rows);
            }
            self.domain.flush_internal_session_stats();
        } else {
            self.domain.enqueue_stats_mutations(
                deltas.into_values().map(|(key, row_delta, modified_rows)| {
                    (key.table_id, row_delta, modified_rows)
                }),
            );
        }
    }

    /// 求值生成列。
    fn evaluate_generated_columns(
        &self,
        table: &astersql_meta_model::TableInfo,
        row: &mut HashMap<String, Option<String>>,
    ) -> SessionResult<()> {
        self.evaluate_generated_columns_inner(table, row, false)
    }
    fn evaluate_ordinary_generated_columns(
        &self,
        table: &astersql_meta_model::TableInfo,
        row: &mut HashMap<String, Option<String>>,
    ) -> SessionResult<()> {
        self.evaluate_generated_columns_inner(table, row, true)
    }
    fn evaluate_generated_columns_inner(
        &self,
        table: &astersql_meta_model::TableInfo,
        row: &mut HashMap<String, Option<String>>,
        skip_embedding: bool,
    ) -> SessionResult<()> {
        for column in table.Columns.iter().filter(|column| column.IsGenerated()) {
            if column.Hidden
                && (column
                    .GeneratedExprString
                    .to_ascii_lowercase()
                    .contains("vec_cosine_distance")
                    || column
                        .GeneratedExprString
                        .to_ascii_lowercase()
                        .contains("vec_l2_distance"))
            {
                row.insert(column.Name.L.clone(), None);
                continue;
            }
            let expression = crate::dml_runtime::ParseGeneratedExpr(&column.GeneratedExprString)?;
            if skip_embedding && astersql_expression::IsEmbedTextFuncCall(&expression) {
                continue;
            }
            let value = match &expression.Kind {
                ast::ExprKind::Function { FnName, Args, .. } if FnName.L == "embed_text" => {
                    let value = self.execute_embed_text(Args, row)?;
                    let vector = if value == CONCRETE_NULL_VALUE {
                        None
                    } else {
                        Some(
                            astersql_types::vector::ParseVectorFloat32(&value)
                                .map_err(|error| SessionError::new(error.to_string()))?,
                        )
                    };
                    self.cast_embedding_generated_value(column, vector, false, None)?
                }
                ast::ExprKind::Function { FnName, Args, .. }
                    if FnName.L == "lower" && Args.len() == 1 =>
                {
                    crate::dml_runtime::EvalExpr(&Args[0], row, None)?
                        .map(|value| value.to_lowercase())
                }
                _ if self.sql_dialect() == ast::SqlDialect::MySQL
                    && column.GetType() == astersql_parser_mysql::r#type::TypeTimestamp
                    && super::mysql_timestamp::timestamp_generation(&expression) =>
                {
                    let local = self.mysql_timestamp_expression_row(table, row)?;
                    relational_expression_value(&expression, &local)?
                        .map(|value| {
                            super::mysql_timestamp::timestamp_for_storage(
                                &value,
                                column.GetDecimal(),
                                *self.time_zone.borrow(),
                            )
                        })
                        .transpose()?
                }
                _ => crate::dml_runtime::EvalExpr(&expression, row, None)?,
            };
            if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                && column.PostgreSQLGenerated.is_some()
                && column.GeneratedStored
            {
                if value
                    .as_ref()
                    .is_some_and(|value| value.parse::<i32>().is_err())
                {
                    return Err(super::query::pg_union_error(
                        "integer out of range in generated expression",
                        "22003",
                    ));
                }
            }
            row.insert(column.Name.L.clone(), value);
        }
        Ok(())
    }

    fn cast_embedding_generated_value(
        &self,
        column: &astersql_meta_model::ColumnInfo,
        vector: Option<astersql_types::vector::VectorFloat32>,
        ignore: bool,
        load_row_count: Option<u64>,
    ) -> SessionResult<Option<String>> {
        let flags = self
            .dml_type_flags()
            .WithTruncateAsWarning(self.dml_type_flags().TruncateAsWarning() || ignore);
        let mut value = if let Some(vector) = vector {
            let datum = astersql_types::datum::NewVectorFloat32Datum(vector);
            let context = astersql_sessionctx_stmtctx::NewStmtCtx();
            match datum.ConvertTo(context.TypeCtx().WithFlags(flags), &column.FieldType) {
                Ok(datum) => {
                    if context.WarningCount() > 0 {
                        self.set_warning_with_code(
                            1265,
                            if let Some(row) = load_row_count {
                                format!(
                                    "Data truncated for column '{}' at row {row}",
                                    column.Name.O
                                )
                            } else {
                                format!("Data truncated for column '{}'", column.Name.O)
                            },
                        );
                    }
                    datum_to_runtime_value(&datum, Some(column))?
                }
                Err(error) => {
                    let message = error.to_string();
                    let message = if let Some(row) = load_row_count
                        && message.to_ascii_lowercase().contains("data too long")
                    {
                        format!("Data truncated for column '{}' at row {row}", column.Name.O)
                    } else {
                        message
                    };
                    if ignore || flags.TruncateAsWarning() {
                        self.set_warning_with_code(1105, message);
                        None
                    } else {
                        return Err(SessionError::new(message));
                    }
                }
            }
        } else {
            None
        };
        if value.is_none() && astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag()) {
            let message = if let Some(row) = load_row_count {
                format!(
                    "Column set to default value; NULL supplied to NOT NULL column '{}' at row {row}",
                    column.Name.O
                )
            } else {
                format!("Column '{}' cannot be null", column.Name.O)
            };
            if ignore || flags.TruncateAsWarning() {
                self.set_warning_with_code(
                    if load_row_count.is_some() { 1263 } else { 1048 },
                    message,
                );
                value = Some(
                    if column.GetType() == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32 {
                        "[]".to_owned()
                    } else {
                        ignored_not_null_value(column)
                    },
                );
            } else {
                return Err(SessionError::new(message));
            }
        }
        Ok(value)
    }

    pub(super) fn fill_embedding_generated_rows(
        &self,
        table: &astersql_meta_model::TableInfo,
        rows: &mut [Option<HashMap<String, Option<String>>>],
        ignore: bool,
        end_load_row_count: Option<u64>,
    ) -> SessionResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut columns = Vec::new();
        for column in table.Columns.iter().filter(|column| column.IsGenerated()) {
            let expr = crate::dml_runtime::ParseGeneratedExpr(&column.GeneratedExprString)?;
            if astersql_expression::IsEmbedTextFuncCall(&expr) {
                columns.push((column, expr));
            }
        }
        if columns.is_empty() {
            return Ok(());
        }
        astersql_expression::CheckEmbedTextAllowed()
            .map_err(|err| SessionError::new(err.to_string()))?;
        let mut inputs = Vec::with_capacity(rows.len() * columns.len());
        let mut tasks = Vec::with_capacity(inputs.capacity());
        for (row_index, row) in rows.iter().enumerate() {
            let Some(row) = row else {
                continue;
            };
            for (column_index, (_, expr)) in columns.iter().enumerate() {
                let ast::ExprKind::Function { Args, .. } = &expr.Kind else {
                    unreachable!()
                };
                let input = (|| -> SessionResult<Option<astersql_expression::EmbedTextArgs>> {
                    let Some(model) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(text) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let mut options = astersql_inference::Options::new();
                    if let Some(arg) = Args.get(2) {
                        if let Some(value) = relational_expression_value(arg, row)?
                            && !value.is_empty()
                        {
                            let json: serde_json::Value =
                                serde_json::from_str(&value).map_err(|_| {
                                    SessionError::new("EMBED_TEXT expects options in JSON format")
                                })?;
                            let object = json.as_object().ok_or_else(|| {
                                SessionError::new("EMBED_TEXT expects options in JSON format")
                            })?;
                            options.extend(
                                object
                                    .iter()
                                    .filter(|(key, _)| !key.ends_with("@search"))
                                    .map(|(key, value)| (key.clone(), value.clone())),
                            );
                        }
                    }
                    Ok(Some(astersql_expression::EmbedTextArgs {
                        Model: model,
                        Text: text,
                        Opts: options,
                    }))
                })()
                .map_err(|error| error.to_string());
                inputs.push(input);
                tasks.push((row_index, column_index));
            }
        }
        if tasks.is_empty() {
            return Ok(());
        }
        let runtime = self.domain.get_embed_fn().ok_or_else(|| {
            SessionError::new("EMBED_TEXT requires an initialized Domain embedding runtime")
        })?;
        let killer = self.sql_killer.clone();
        let results = astersql_executor::insert_common::evaluate_embedding_inputs(
            &|args| {
                let values =
                    runtime.embed_with_context(&args.Model, &args.Text, &args.Opts, &|| {
                        (killer.GetKillSignal() > 0).then(|| "context canceled".to_owned())
                    })?;
                astersql_types::vector::CheckVectorDimValid(values.len() as i32)
                    .map_err(|error| error.to_string())?;
                astersql_types::vector::CreateVectorFloat32(&values)
                    .map_err(|error| error.to_string())?;
                Ok(values)
            },
            &inputs,
            &|| (killer.GetKillSignal() > 0).then(|| "context canceled".to_owned()),
        )
        .map_err(SessionError::new)?;
        let row_count = rows.len() as u64;
        for (index, result) in results.into_iter().enumerate() {
            let (row_index, column_index) = tasks[index];
            let row = rows[row_index]
                .as_mut()
                .expect("task was created from a non-nil row");
            let column = columns[column_index].0;
            let vector = match result {
                Ok(Some(values)) => {
                    astersql_types::vector::CheckVectorDimValid(values.len() as i32)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    Some(
                        astersql_types::vector::CreateVectorFloat32(&values)
                            .map_err(|error| SessionError::new(error.to_string()))?,
                    )
                }
                Ok(None) => None,
                Err(error) if ignore || self.dml_type_flags().TruncateAsWarning() => {
                    self.set_warning_with_code(1105, error);
                    None
                }
                Err(error) => return Err(SessionError::new(error)),
            };
            let load_row_count =
                end_load_row_count.map(|end| end.saturating_sub(row_count) + row_index as u64 + 1);
            let value =
                self.cast_embedding_generated_value(column, vector, ignore, load_row_count)?;
            row.insert(column.Name.L.clone(), value);
        }
        Ok(())
    }

    fn validate_unique_indexes<'a>(
        table: &astersql_meta_model::TableInfo,
        rows: impl IntoIterator<Item = &'a HashMap<String, Option<String>>>,
        flags: astersql_types::Flags,
    ) -> SessionResult<()> {
        let rows = rows.into_iter().collect::<Vec<_>>();
        for index in table
            .Indices
            .iter()
            .filter(|index| index.Unique && index.State == astersql_meta_model::StatePublic)
        {
            let mut seen = HashSet::new();
            for row in &rows {
                if !index.ConditionExprString.is_empty() {
                    let condition =
                        crate::dml_runtime::ParseGeneratedExpr(&index.ConditionExprString)?;
                    if !row_matches_simple_where(row, &condition) {
                        continue;
                    }
                }
                for values in relational_index_value_rows(table, index, row, flags)? {
                    if values.iter().any(astersql_types::datum::Datum::IsNull) {
                        continue;
                    }
                    let encoded = astersql_tablecodec::codec::EncodeKey(
                        astersql_tablecodec::time::UTC,
                        Vec::new(),
                        values.clone(),
                    )
                    .map_err(|error| session_error("encode unique index values", error))?;
                    if !seen.insert(encoded) {
                        let value = values
                            .iter()
                            .map(|value| value.ToString().unwrap_or_default())
                            .collect::<Vec<_>>()
                            .join("-");
                        return Err(SessionError::new(format!(
                            "[kv:1062]Duplicate entry '{value}' for key '{}.{}'",
                            table.Name.O, index.Name.O
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Find an existing physical row that conflicts with an incoming unique key.
    fn relational_unique_conflict(
        table: &astersql_meta_model::TableInfo,
        rows: &HashMap<Vec<u8>, HashMap<String, Option<String>>>,
        incoming_row: &HashMap<String, Option<String>>,
        flags: astersql_types::Flags,
        exclude_key: Option<&[u8]>,
    ) -> SessionResult<Option<(Vec<u8>, String)>> {
        // Clustered primary keys are the physical row keys. INSERT already
        // checks those keys directly, including rows written earlier in the
        // same statement. Rechecking scans the growing batch quadratically.
        for index in table.Indices.iter().filter(|index| {
            index.Unique
                && index.State == astersql_meta_model::StatePublic
                && (exclude_key.is_some()
                    || !index.Primary
                    || !(table.PKIsHandle || table.IsCommonHandle))
        }) {
            if !index.ConditionExprString.is_empty() {
                let condition = crate::dml_runtime::ParseGeneratedExpr(&index.ConditionExprString)?;
                if !row_matches_simple_where(incoming_row, &condition) {
                    continue;
                }
            }
            let incoming = relational_index_value_rows(table, index, incoming_row, flags)?
                .into_iter()
                .filter(|values| !values.iter().any(astersql_types::datum::Datum::IsNull))
                .map(|values| {
                    let encoded = astersql_tablecodec::codec::EncodeKey(
                        astersql_tablecodec::time::UTC,
                        Vec::new(),
                        values.clone(),
                    )
                    .map_err(|error| session_error("encode incoming unique index values", error))?;
                    Ok((encoded, values))
                })
                .collect::<SessionResult<Vec<_>>>()?;
            for (key, existing_row) in rows {
                if exclude_key.is_some_and(|excluded| key.as_slice() == excluded) {
                    continue;
                }
                if !index.ConditionExprString.is_empty() {
                    let condition =
                        crate::dml_runtime::ParseGeneratedExpr(&index.ConditionExprString)?;
                    if !row_matches_simple_where(existing_row, &condition) {
                        continue;
                    }
                }
                for existing in relational_index_value_rows(table, index, existing_row, flags)? {
                    if existing.iter().any(astersql_types::datum::Datum::IsNull) {
                        continue;
                    }
                    let encoded = astersql_tablecodec::codec::EncodeKey(
                        astersql_tablecodec::time::UTC,
                        Vec::new(),
                        existing,
                    )
                    .map_err(|error| session_error("encode existing unique index values", error))?;
                    if let Some((_, values)) =
                        incoming.iter().find(|(incoming, _)| incoming == &encoded)
                    {
                        let value = values
                            .iter()
                            .map(|value| value.ToString().unwrap_or_default())
                            .collect::<Vec<_>>()
                            .join("-");
                        return Ok(Some((
                            key.clone(),
                            format!(
                                "[kv:1062]Duplicate entry '{value}' for key '{}.{}'",
                                table.Name.O, index.Name.O
                            ),
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    /// TiDB's optimistic transaction defers uniqueness checks against rows in
    /// its start snapshot until prewrite. Conflicts created only by this
    /// transaction remain statement errors, so multi-row INSERT atomicity is
    /// unchanged.
    fn defer_optimistic_insert_constraint(
        &self,
        table: &astersql_meta_model::TableInfo,
        conflict_key: &[u8],
        message: &str,
    ) -> SessionResult<bool> {
        let snapshot_contains_conflict = {
            let state = self.state.borrow();
            let Some(transaction) = state.transaction.as_ref() else {
                return Ok(false);
            };
            if state.transaction_pessimistic
                || state.constraint_check_in_place
                || table.TempTableType != astersql_meta_model::TempTableNone
            {
                return Ok(false);
            }
            match transaction.GetSnapshot().Get(
                &kv::Context::default(),
                kv::Key(conflict_key.to_vec()),
                &[],
            ) {
                Ok(_) => true,
                Err(error) if kv::IsErrNotFound(&error) => false,
                Err(error) => {
                    return Err(session_error("read optimistic constraint snapshot", error));
                }
            }
        };
        if snapshot_contains_conflict {
            self.state
                .borrow_mut()
                .deferred_optimistic_constraint_errors
                .entry(conflict_key.to_vec())
                .or_insert_with(|| message.to_owned());
        }
        Ok(snapshot_contains_conflict)
    }

    /// Probe encoded secondary-unique index KVs for a narrowed UPDATE.
    /// Entries already owned by the current row are allowed; every other
    /// existing distinct key is a duplicate.
    fn relational_unique_kv_conflict(
        &self,
        table: &astersql_meta_model::TableInfo,
        original_row: &HashMap<String, Option<String>>,
        incoming_row: &HashMap<String, Option<String>>,
        flags: astersql_types::Flags,
    ) -> SessionResult<Option<String>> {
        let original_keys = encode_relational_unique_index_entries(table, original_row, flags)?
            .into_iter()
            .map(|(key, _, _)| key.0)
            .collect::<HashSet<_>>();
        for (key, values, index_name) in
            encode_relational_unique_index_entries(table, incoming_row, flags)?
        {
            if original_keys.contains(&key.0) {
                continue;
            }
            if self.read_raw_kv(key)?.is_some() {
                let value = values
                    .iter()
                    .map(|value| value.ToString().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("-");
                return Ok(Some(format!(
                    "[kv:1062]Duplicate entry '{value}' for key '{}.{index_name}'",
                    table.Name.O
                )));
            }
        }
        Ok(None)
    }

    fn cascade_foreign_key_updates(
        &self,
        parent: &astersql_meta_model::TableInfo,
        before: &[HashMap<String, Option<String>>],
        after: &[HashMap<String, Option<String>>],
    ) -> SessionResult<()> {
        self.cascade_foreign_key_updates_at_depth(parent, before, after, 0)
    }

    fn cascade_foreign_key_updates_at_depth(
        &self,
        parent: &astersql_meta_model::TableInfo,
        before: &[HashMap<String, Option<String>>],
        after: &[HashMap<String, Option<String>>],
        depth: usize,
    ) -> SessionResult<()> {
        if !self.state.borrow().foreign_key_checks {
            return Ok(());
        }
        let current_database = self.current_database();
        if !self
            .domain
            .stats_context()
            .has_referred_foreign_keys(&current_database, &parent.Name.L)
        {
            return Ok(());
        }
        let children = self
            .domain
            .stats_context()
            .catalog()
            .into_iter()
            .filter(|((database, _), (_, table))| {
                table.ForeignKeys.iter().any(|foreign_key| {
                    foreign_key.OnUpdate == 2
                        && foreign_key.RefTable.L == parent.Name.L
                        && (foreign_key.RefSchema.L.is_empty()
                            || foreign_key.RefSchema.L == *database
                            || foreign_key.RefSchema.L == current_database)
                })
            })
            .map(|((database, name), (_, table))| (database, name, table))
            .collect::<Vec<_>>();
        let flags = self.dml_type_flags();
        for (database, child_name, child) in children {
            let mlog = RuntimeMLog::for_table(self, &database, &child, flags)?;
            let mut child_rows = self
                .scan_registered_table(&child)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>();
            let original = child_rows.clone();
            for foreign_key in child.ForeignKeys.iter().filter(|foreign_key| {
                foreign_key.OnUpdate == 2
                    && foreign_key.RefTable.L == parent.Name.L
                    && (foreign_key.RefSchema.L.is_empty()
                        || foreign_key.RefSchema.L == database
                        || foreign_key.RefSchema.L == current_database)
            }) {
                let mut updated_parent_values = HashMap::new();
                for (old_parent, new_parent) in before.iter().zip(after) {
                    let old_values = foreign_key
                        .RefCols
                        .iter()
                        .map(|column| old_parent.get(&column.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>();
                    let new_values = foreign_key
                        .RefCols
                        .iter()
                        .map(|column| new_parent.get(&column.L).cloned().flatten())
                        .collect::<Vec<_>>();
                    let Some(old_values) = old_values else {
                        continue;
                    };
                    if new_values.iter().all(Option::is_some)
                        && new_values
                            .iter()
                            .filter_map(Clone::clone)
                            .eq(old_values.iter().cloned())
                    {
                        continue;
                    }
                    // Multiple parent rows may expose the same non-unique old
                    // key. TiDB cascades using the first changed parent row;
                    // once the child key changes it no longer matches later
                    // entries. `or_insert` preserves that ordering contract.
                    updated_parent_values
                        .entry(old_values)
                        .or_insert(new_values);
                }
                for child_row in &mut child_rows {
                    let child_values = foreign_key
                        .Cols
                        .iter()
                        .map(|column| child_row.get(&column.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>();
                    if let Some(new_values) = child_values
                        .as_ref()
                        .and_then(|values| updated_parent_values.get(values))
                    {
                        for (column, value) in foreign_key.Cols.iter().zip(new_values) {
                            child_row.insert(column.L.clone(), value.clone());
                        }
                    }
                }
            }
            let mut mutations = Vec::new();
            let mut changed_before = Vec::new();
            let mut changed_after = Vec::new();
            for (old, new) in original.iter().zip(&child_rows) {
                if old == new {
                    continue;
                }
                changed_before.push(old.clone());
                changed_after.push(new.clone());
                let (old_key, _) = encode_relational_row(&child, old, flags)?;
                let (new_key, new_value) =
                    self.encode_relational_row_for_write(&child, new, flags)?;
                if old_key != new_key {
                    mutations.push((old_key, None));
                }
                mutations.push((new_key, Some(new_value)));
                if let Some(mlog) = &mlog
                    && mlog.tracked_changed(&child, old, new)
                {
                    mlog.append(
                        &child,
                        old,
                        astersql_table::mview_log::MLogDMLType::Update,
                        -1,
                        &mut mutations,
                    )?;
                    mlog.append(
                        &child,
                        new,
                        astersql_table::mview_log::MLogDMLType::Update,
                        1,
                        &mut mutations,
                    )?;
                }
            }
            if !mutations.is_empty() {
                if depth >= 15 {
                    return Err(SessionError::new("foreign-key cascade depth exceeded"));
                }
                let _child_write = self.register_schema_write(&database)?;
                Self::validate_unique_indexes(&child, child_rows.iter(), flags)?;
                // Cascading an update into the child is itself a parent-key
                // update for any tables that reference that child. Validate
                // their RESTRICT/NO ACTION edges before staging mutations so
                // the whole statement rolls back atomically on failure.
                self.validate_restrict_foreign_key_updates(&child, &original, &child_rows)?;
                self.cascade_foreign_key_updates_at_depth(
                    &child,
                    &changed_before,
                    &changed_after,
                    depth + 1,
                )?;
                let affected = mutations.len() as u64;
                self.apply_relational_mutations(
                    &child_name,
                    "ForeignKeyCascadeUpdate",
                    mutations,
                    unique_lock_keys_for_rows(&child, child_rows.iter()),
                    affected,
                    0,
                    0,
                    0,
                )?;
            }
        }
        Ok(())
    }

    fn validate_restrict_foreign_key_updates(
        &self,
        parent: &astersql_meta_model::TableInfo,
        before: &[HashMap<String, Option<String>>],
        after: &[HashMap<String, Option<String>>],
    ) -> SessionResult<()> {
        let current_database = self.current_database();
        if !self
            .domain
            .stats_context()
            .has_referred_foreign_keys(&current_database, &parent.Name.L)
        {
            return Ok(());
        }
        for ((database, child_name), (_, child)) in self.domain.stats_context().catalog() {
            for foreign_key in child.ForeignKeys.iter().filter(|foreign_key| {
                foreign_key.OnUpdate != 2
                    && foreign_key.RefTable.L == parent.Name.L
                    && (foreign_key.RefSchema.L.is_empty()
                        || foreign_key.RefSchema.L == database
                        || foreign_key.RefSchema.L == current_database)
            }) {
                let child_rows = self.scan_latest_with_transaction_overlay(&child)?;
                for (old_parent, new_parent) in before.iter().zip(after) {
                    let old_values = foreign_key
                        .RefCols
                        .iter()
                        .map(|column| old_parent.get(&column.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>();
                    let new_values = foreign_key
                        .RefCols
                        .iter()
                        .map(|column| new_parent.get(&column.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>();
                    let Some(old_values) = old_values else {
                        continue;
                    };
                    if new_values.as_ref() == Some(&old_values) {
                        continue;
                    }
                    let referenced = child_rows.iter().any(|(_, row)| {
                        foreign_key
                            .Cols
                            .iter()
                            .map(|column| row.get(&column.L).cloned().flatten())
                            .collect::<Option<Vec<_>>>()
                            .as_ref()
                            == Some(&old_values)
                    });
                    if referenced {
                        return Err(self.foreign_key_error(
                            format!(
                                "[kv:1451]Cannot delete or update a parent row: a foreign key \
                             constraint fails (`{database}`.`{child_name}`, CONSTRAINT `{}`)",
                                foreign_key.Name.O
                            ),
                            foreign_key.OnUpdate == 1,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn cascade_foreign_key_deletes(
        &self,
        parent: &astersql_meta_model::TableInfo,
        deleted: &[HashMap<String, Option<String>>],
    ) -> SessionResult<()> {
        if self.state.borrow().adapter_dml_statement_staged {
            self.state.borrow_mut().pending_fk_delete_cascades.push(
                RuntimeForeignKeyDeleteCascade {
                    parent: parent.clone(),
                    deleted: deleted.to_vec(),
                },
            );
            return Ok(());
        }
        self.cascade_foreign_key_deletes_at_depth(parent, deleted, 0)
            .map(|_| ())
    }

    pub(super) fn execute_pending_fk_delete_cascade(
        &self,
        pending: &RuntimeForeignKeyDeleteCascade,
    ) -> SessionResult<()> {
        self.cascade_foreign_key_deletes_at_depth(&pending.parent, &pending.deleted, 0)
            .map(|_| ())
    }

    fn cascade_foreign_key_deletes_at_depth(
        &self,
        parent: &astersql_meta_model::TableInfo,
        deleted: &[HashMap<String, Option<String>>],
        depth: usize,
    ) -> SessionResult<HashSet<Vec<u8>>> {
        if !self.state.borrow().foreign_key_checks {
            return Ok(HashSet::new());
        }
        if depth >= 15 && !deleted.is_empty() {
            return Err(SessionError::new("foreign-key cascade depth exceeded"));
        }
        let current_database = self.current_database();
        let children = self
            .domain
            .stats_context()
            .catalog()
            .into_iter()
            .map(|((database, name), (_, table))| (database, name, table))
            .collect::<Vec<_>>();
        let flags = self.dml_type_flags();
        let mut cascaded_deleted_keys = HashSet::new();
        for (database, child_name, child) in children {
            let relevant_foreign_keys = child
                .ForeignKeys
                .iter()
                .filter(|foreign_key| {
                    foreign_key.RefTable.L == parent.Name.L
                        && (foreign_key.RefSchema.L.is_empty()
                            || foreign_key.RefSchema.L == database
                            || foreign_key.RefSchema.L == current_database)
                })
                .collect::<Vec<_>>();
            if relevant_foreign_keys.is_empty() {
                continue;
            }
            let mlog = RuntimeMLog::for_table(self, &database, &child, flags)?;
            let parent_key_sets = relevant_foreign_keys
                .iter()
                .map(|foreign_key| {
                    let keys = deleted
                        .iter()
                        .filter_map(|parent_row| {
                            foreign_key
                                .RefCols
                                .iter()
                                .map(|column| parent_row.get(&column.L).cloned().flatten())
                                .collect::<Option<Vec<_>>>()
                        })
                        .collect::<HashSet<_>>();
                    (*foreign_key, keys)
                })
                .collect::<Vec<_>>();
            // Pessimistic FK checks are current reads. A parent DELETE may
            // have waited for a concurrent child INSERT to commit, so using
            // the transaction's original snapshot here would miss that row.
            let child_rows = self
                .scan_latest_with_transaction_overlay(&child)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>();
            let mut deleted_children = Vec::new();
            let mut updated_children = Vec::new();
            let mut deleted_child_keys = HashSet::new();
            let mut updated_child_keys = HashSet::new();
            for row in &child_rows {
                // A self-referencing row such as `(id,pid)=(0,0)` is already
                // part of the parent's deletion set. Do not enqueue it again,
                // otherwise recursion never makes progress.
                if child.ID == parent.ID && deleted.iter().any(|deleted| deleted == row) {
                    continue;
                }
                for (foreign_key, parent_keys) in &parent_key_sets {
                    let matches_parent = foreign_key
                        .Cols
                        .iter()
                        .map(|column| row.get(&column.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>()
                        .is_some_and(|child_values| parent_keys.contains(&child_values));
                    if !matches_parent {
                        continue;
                    }
                    match foreign_key.OnDelete {
                        2 => {
                            let row_key = encode_relational_row(&child, row, flags)?.0.0;
                            if deleted_child_keys.insert(row_key) {
                                deleted_children.push(row.clone());
                            }
                        }
                        3 => {
                            let mut updated = row.clone();
                            for column in &foreign_key.Cols {
                                updated.insert(column.L.clone(), None);
                            }
                            let row_key = encode_relational_row(&child, row, flags)?.0.0;
                            if updated_child_keys.insert(row_key) {
                                updated_children.push((row.clone(), updated));
                            }
                        }
                        _ => {
                            return Err(self.foreign_key_error(
                                format!(
                                    "[kv:1451]Cannot delete or update a parent row: a foreign key \
                                 constraint fails (`{database}`.`{child_name}`, CONSTRAINT `{}`)",
                                    foreign_key.Name.O
                                ),
                                foreign_key.OnDelete == 1,
                            ));
                        }
                    }
                }
            }
            if deleted_children.is_empty() && updated_children.is_empty() {
                continue;
            }
            let _child_write = self.register_schema_write(&database)?;
            let recursively_deleted =
                self.cascade_foreign_key_deletes_at_depth(&child, &deleted_children, depth + 1)?;
            cascaded_deleted_keys.extend(recursively_deleted);
            for row in &deleted_children {
                cascaded_deleted_keys.insert(encode_relational_row(&child, row, flags)?.0.0);
            }
            // If multiple foreign keys (possibly at different recursion
            // levels) affect the same row, DELETE dominates SET NULL.
            // Otherwise an outer UPDATE staged after an inner DELETE would
            // resurrect the row.
            updated_children.retain(|(old, _)| {
                encode_relational_row(&child, old, flags)
                    .is_ok_and(|(key, _)| !cascaded_deleted_keys.contains(&key.0))
            });
            if !updated_children.is_empty() {
                let before = updated_children
                    .iter()
                    .map(|(old, _)| old.clone())
                    .collect::<Vec<_>>();
                let after = updated_children
                    .iter()
                    .map(|(_, new)| new.clone())
                    .collect::<Vec<_>>();
                // SET NULL is an UPDATE of the child. Any table referencing a
                // changed child key must be checked (or cascaded) before a
                // mutation is staged, preserving statement atomicity.
                self.validate_restrict_foreign_key_updates(&child, &before, &after)?;
                self.cascade_foreign_key_updates_at_depth(&child, &before, &after, depth + 1)?;
            }
            let mut mutations = Vec::new();
            for row in &deleted_children {
                let (key, _) = encode_relational_row(&child, row, flags)?;
                mutations.push((key, None));
                mutations.extend(relational_index_mutations(&child, Some(row), None, flags)?);
                if let Some(mlog) = &mlog {
                    mlog.append(
                        &child,
                        row,
                        astersql_table::mview_log::MLogDMLType::Delete,
                        -1,
                        &mut mutations,
                    )?;
                }
            }
            for (old, new) in &updated_children {
                let (old_key, _) = encode_relational_row(&child, old, flags)?;
                let (new_key, new_value) =
                    self.encode_relational_row_for_write(&child, new, flags)?;
                if old_key != new_key {
                    mutations.push((old_key, None));
                }
                mutations.extend(relational_index_mutations(
                    &child,
                    Some(old),
                    Some(new),
                    flags,
                )?);
                mutations.push((new_key, Some(new_value)));
                if let Some(mlog) = &mlog
                    && mlog.tracked_changed(&child, old, new)
                {
                    mlog.append(
                        &child,
                        old,
                        astersql_table::mview_log::MLogDMLType::Update,
                        -1,
                        &mut mutations,
                    )?;
                    mlog.append(
                        &child,
                        new,
                        astersql_table::mview_log::MLogDMLType::Update,
                        1,
                        &mut mutations,
                    )?;
                }
            }
            if !mutations.is_empty() {
                let lock_rows = deleted_children
                    .iter()
                    .chain(updated_children.iter().map(|(old, _)| old));
                self.apply_relational_mutations(
                    &child_name,
                    "ForeignKeyCascadeDelete",
                    mutations,
                    unique_lock_keys_for_rows(&child, lock_rows),
                    (deleted_children.len() + updated_children.len()) as u64,
                    0,
                    0,
                    0,
                )?;
            }
        }
        Ok(cascaded_deleted_keys)
    }

    /// 普通主键 INSERT 可逐键检查冲突，无需先把整张表加载到内存。
    pub(crate) fn relational_insert_requires_existing_rows(
        replace: bool,
        ignore: bool,
        has_on_duplicate: bool,
        has_secondary_unique_index: bool,
    ) -> bool {
        replace || ignore || has_on_duplicate || has_secondary_unique_index
    }

    pub(crate) fn bulk_load_skips_committed_primary_key_check(
        configured_table: Option<&str>,
        database: &str,
        table: &str,
        requires_existing_rows: bool,
    ) -> bool {
        if requires_existing_rows {
            return false;
        }
        configured_table
            .and_then(|configured| configured.split_once('.'))
            .is_some_and(|(configured_database, configured_table)| {
                configured_database.eq_ignore_ascii_case(database)
                    && configured_table.eq_ignore_ascii_case(table)
            })
    }

    /// 执行关系型 INSERT 计划。
    pub(super) fn execute_relational_insert(
        &self,
        statement: &ast::InsertStmt,
        plan: crate::dml_runtime::InsertPlan,
        from_select: bool,
        select_columns: Option<&[String]>,
    ) -> SessionResult<()> {
        self.execute_relational_insert_with_load_counts(
            statement,
            plan,
            from_select,
            select_columns,
            None,
        )
        .map(|_| ())
    }

    /// Return rows actually copied/deleted, excluding unchanged REPLACE rows.
    pub(super) fn execute_relational_insert_with_load_counts(
        &self,
        statement: &ast::InsertStmt,
        plan: crate::dml_runtime::InsertPlan,
        from_select: bool,
        select_columns: Option<&[String]>,
        embedding_load_row_count: Option<u64>,
    ) -> SessionResult<(u64, u64)> {
        self.execute_relational_insert_with_output(
            statement,
            plan,
            from_select,
            select_columns,
            embedding_load_row_count,
            None,
        )
    }

    /// Validate identity rewrite inputs without evaluating expressions or allocating.
    pub(super) fn validate_pg_identity_inputs(
        &self,
        statement: &ast::InsertStmt,
        table: &astersql_meta_model::TableInfo,
    ) -> SessionResult<()> {
        if self.sql_dialect() != ast::SqlDialect::PostgreSQL
            || !table
                .Columns
                .iter()
                .any(|column| column.PostgreSQLIdentity.is_some())
        {
            return Ok(());
        }
        let columns = if statement.Columns.is_empty() {
            table
                .Columns
                .iter()
                .filter(|c| !c.Hidden && !c.IsGenerated())
                .map(Some)
                .collect::<Vec<_>>()
        } else {
            statement
                .Columns
                .iter()
                .map(|name| table.Columns.iter().find(|c| c.Name.L == name.Name.L))
                .collect()
        };
        for expressions in &statement.Lists {
            for (column, expression) in columns.iter().zip(expressions) {
                let Some(column) = column else { continue };
                let Some(identity) = &column.PostgreSQLIdentity else {
                    continue;
                };
                if matches!(
                    expression.Kind,
                    ast::ExprKind::DefaultValue | ast::ExprKind::NamedDefault(_)
                ) {
                    continue;
                }
                // Unknown string literals are coerced during analysis even when
                // USER later discards the expression. Never evaluate runtime terms.
                if is_typed_literal(expression) {
                    let value =
                        self.relational_query_expression_value(expression, &HashMap::new(), None)?;
                    let check = match column.GetType() {
                        astersql_parser_mysql::r#type::TypeShort => {
                            astersql_expression::pg_cast_int2(value.as_deref()).map(|_| ())
                        }
                        astersql_parser_mysql::r#type::TypeLong => {
                            astersql_expression::pg_cast_int4(value.as_deref()).map(|_| ())
                        }
                        _ => astersql_expression::pg_cast_int8(value.as_deref()).map(|_| ()),
                    };
                    check.map_err(|error| {
                        SessionError::with_source(
                            error.to_string(),
                            astersql_errors::SharedError::new(error),
                        )
                    })?;
                }
                if identity.Always
                    && !statement.PostgreSQLOverrideSystem
                    && !statement.PostgreSQLOverrideUser
                {
                    return Err(super::query::pg_union_error(
                        &format!(
                            "cannot insert a non-DEFAULT value into column \"{}\": identity column defined as GENERATED ALWAYS",
                            column.Name.O
                        ),
                        "428C9",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn execute_relational_insert_with_output(
        &self,
        statement: &ast::InsertStmt,
        plan: crate::dml_runtime::InsertPlan,
        from_select: bool,
        select_columns: Option<&[String]>,
        embedding_load_row_count: Option<u64>,
        returning_output: Option<&mut Option<ConcreteRecordSet>>,
    ) -> SessionResult<(u64, u64)> {
        let insert_started = std::time::Instant::now();
        // Go's ResetContextOfStmt turns truncation into warnings for INSERT
        // IGNORE even under a strict sql_mode, preserving a valid numeric
        // prefix such as `1` from `1a`.
        let flags = self.dml_type_flags();
        let flags = flags.WithTruncateAsWarning(flags.TruncateAsWarning() || plan.Ignore);
        let client_found_rows = self.state.borrow().client_capability
            & astersql_parser_mysql::r#const::ClientFoundRows
            != 0;
        let sql_mode = astersql_parser_mysql::r#const::GetSQLMode(&self.state.borrow().sql_mode)
            .unwrap_or(astersql_parser_mysql::r#const::SQLMode(0));
        let strict_sql_mode = sql_mode.HasStrictMode();
        let no_auto_value_on_zero =
            sql_mode.0 & astersql_parser_mysql::r#const::ModeNoAutoValueOnZero.0 != 0;
        let current_database = self.current_database();
        let database = statement
            .Table
            .as_ref()
            .and_then(|table| table.TableRefs.Left.as_deref())
            .and_then(|source| match source {
                ast::ResultSetNode::TableSource(source) => Some(source.Source.Schema.L.as_str()),
                _ => None,
            })
            .filter(|database| !database.is_empty())
            .unwrap_or(current_database.as_str());
        let mut table = self
            .resolve_runtime_table(database, &plan.Table)
            .ok_or_else(|| SessionError::new(format!("unknown DML table {}", plan.Table)))?;
        // Select real public unique indexes: no target uses every supported
        // arbiter, while column inference keeps non-target checks on the normal path.
        if statement.PostgreSQLConflict.is_some()
            && self.sql_dialect() != ast::SqlDialect::PostgreSQL
        {
            return Err(SessionError::new(
                "unsupported PostgreSQL conflict target or action",
            ));
        }
        let pg_arbiter = statement
            .PostgreSQLConflict
            .as_ref()
            .map(|clause| pg_conflict_arbiter(&table, clause))
            .transpose()?;
        let pg_update = statement
            .PostgreSQLConflict
            .as_ref()
            .filter(|clause| clause.Action == ast::PostgreSQLConflictAction::DoUpdate);
        let target_alias = statement
            .Table
            .as_ref()
            .and_then(|refs| refs.TableRefs.Left.as_deref())
            .and_then(|source| match source {
                ast::ResultSetNode::TableSource(source) if !source.AsName.L.is_empty() => {
                    Some(source.AsName.L.as_str())
                }
                _ => None,
            })
            .unwrap_or(table.Name.L.as_str());
        let pg_assignments = pg_update
            .map(|clause| {
                let mut assigned = HashSet::new();
                clause
                    .UpdateAssignments
                    .iter()
                    .map(|assignment| {
                        if !assignment.Column.Table.L.is_empty()
                            || !assignment.Column.Schema.L.is_empty()
                        {
                            return Err(super::query::pg_union_error(
                                "qualified SET target is not allowed",
                                "42703",
                            ));
                        }
                        let name = &assignment.Column.Name.L;
                        if !table.Columns.iter().any(|column| column.Name.L == *name) {
                            return Err(super::query::pg_union_error(
                                "unknown SET target column",
                                "42703",
                            ));
                        }
                        if !assigned.insert(name.clone()) {
                            return Err(super::query::pg_union_error(
                                "multiple assignments to the same column",
                                "42601",
                            ));
                        }
                        Ok((
                            name.clone(),
                            pg_conflict_bind_expression(&assignment.Expr, &table, target_alias)?,
                        ))
                    })
                    .collect::<SessionResult<Vec<_>>>()
            })
            .transpose()?;
        let pg_update_predicate = pg_update
            .and_then(|clause| clause.UpdatePredicate.as_ref())
            .map(|predicate| pg_conflict_bind_predicate(predicate, &table, target_alias))
            .transpose()?;
        let _pg_cast_types = if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            Some(PgCastTable::enter_table(&table))
        } else {
            None
        };
        let mlog = RuntimeMLog::for_table(self, database, &table, flags)?;
        if pg_update.is_some()
            && (mlog.is_some() || table.Columns.iter().any(|column| column.IsGenerated()))
        {
            return Err(super::query::pg_union_error(
                "conflict update on generated or logged tables is unsupported",
                "0A000",
            ));
        }
        self.validate_pg_identity_inputs(statement, &table)?;
        let has_foreign_key_checks = !table.ForeignKeys.is_empty();
        self.record_transaction_table_write(&table);
        if let Some(indexes) = RUNTIME_PENDING_WRITE_INDEXES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(
                runtime_domain_id(&self.domain),
                database.to_ascii_lowercase(),
                plan.Table.to_ascii_lowercase(),
            ))
            .cloned()
        {
            for index in indexes {
                if !table
                    .Indices
                    .iter()
                    .any(|existing| existing.Name.L == index.Name.L)
                {
                    table.Indices.push(index);
                }
            }
        }
        let input_columns = if statement.Columns.is_empty() {
            let all_columns = table
                .Columns
                .iter()
                .filter(|column| column.State == astersql_meta_model::StatePublic)
                .map(|column| column.Name.L.clone())
                .collect::<Vec<_>>();
            if statement
                .Lists
                .first()
                .is_some_and(|expressions| expressions.len() == all_columns.len())
            {
                // MySQL accepts explicit DEFAULT placeholders for generated
                // columns in a full-width VALUES tuple. Generated values are
                // recalculated below before the row is encoded.
                all_columns
            } else {
                table
                    .Columns
                    .iter()
                    .filter(|column| {
                        column.State == astersql_meta_model::StatePublic
                            && !column.Hidden
                            && !column.IsGenerated()
                    })
                    .map(|column| column.Name.L.clone())
                    .collect::<Vec<_>>()
            }
        } else {
            statement
                .Columns
                .iter()
                .map(|column| column.Name.L.clone())
                .collect()
        };
        if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            for name in &input_columns {
                if !table.Columns.iter().any(|column| column.Name.L == *name) {
                    return Err(super::query::pg_union_error(
                        "unknown INSERT target column",
                        "42703",
                    ));
                }
            }
        }
        let mut mutations = Vec::new();
        let mut pg_updated_keys = HashSet::new();
        let records = statement.Lists.len() as u64;
        let mut affected_rows = 0;
        let mut copied_rows = 0;
        let mut deleted_rows = 0;
        let mut touched_rows = 0;
        let mut updated_record_rows = 0;
        let mut updated_before = Vec::new();
        let mut updated_after = Vec::new();
        let mut has_deferred_optimistic_constraint = false;
        let mut last_insert_id = 0;
        let mut alloc_count = 0;
        let mut rebase_count = 0;
        let mut lock_rows = Vec::new();
        let mut unchanged_lock_rows = Vec::new();
        let mut unchanged_record_keys = Vec::new();
        let has_secondary_unique_index = table.Indices.iter().any(|index| {
            index.Unique
                // A nonclustered PRIMARY KEY is a separate unique index; its
                // row handle is newly allocated and cannot detect duplicates.
                && ((!index.Primary && !index.Name.L.eq_ignore_ascii_case("primary"))
                    || (!table.PKIsHandle && !table.IsCommonHandle))
                && index.State == astersql_meta_model::StatePublic
        });
        let requires_existing_rows = pg_arbiter.is_some()
            || Self::relational_insert_requires_existing_rows(
                plan.Replace,
                plan.Ignore,
                !plan.OnDuplicate.is_empty(),
                has_secondary_unique_index,
            );
        let skip_committed_primary_key_check = Self::bulk_load_skips_committed_primary_key_check(
            std::env::var("ASTERSQL_BULK_LOAD_ASSUME_ABSENT_TABLE")
                .ok()
                .as_deref(),
            database,
            &plan.Table,
            requires_existing_rows,
        );
        let pessimistic_transaction = {
            let state = self.state.borrow();
            state.transaction.is_some()
                && state.transaction_pessimistic
                && state.constraint_check_in_place_pessimistic
        };
        // Go performs autocommit INSERT conflict reads and writes in the same
        // transaction. Reusing one transaction keeps every VALUES tuple on one
        // statement snapshot and avoids an extra PD timestamp before commit.
        let mut statement_transaction =
            if !pessimistic_transaction && self.state.borrow().transaction.is_none() {
                Some(
                    self.domain
                        .storage()
                        .with_storage(|store| store.Begin(&[]))
                        .map_err(|error| session_error("begin INSERT transaction", error))?,
                )
            } else {
                None
            };
        if let Some(transaction) = statement_transaction.as_mut() {
            let priority = if statement.Priority == astersql_parser_mysql::r#const::LowPriority.0 {
                kv::PriorityLow
            } else if statement.Priority == astersql_parser_mysql::r#const::HighPriority.0 {
                kv::PriorityHigh
            } else {
                kv::PriorityNormal
            };
            transaction.SetOption(kv::Priority, Some(Box::new(priority)));
        }
        let check_insert_started = std::time::Instant::now();
        let prefetch_started = std::time::Instant::now();
        let point_prefetch_clustered_upsert = !plan.Replace
            && !plan.Ignore
            && !plan.OnDuplicate.is_empty()
            && (table.PKIsHandle || table.IsCommonHandle)
            && !has_secondary_unique_index
            && statement_transaction.is_some();
        // Preserve repeated unique keys from VALUES in the first conflict read.
        // A table scan here would resolve their locks before BatchGet could see
        // them (Go 0073665a65's repeated-lock INSERT regression).
        let prefetch_secondary_upsert = self.sql_dialect() == ast::SqlDialect::MySQL
            && !plan.Replace
            && !plan.Ignore
            && !plan.OnDuplicate.is_empty()
            && has_secondary_unique_index
            && statement_transaction.is_some();
        let mut working_rows = if requires_existing_rows
            && !point_prefetch_clustered_upsert
            && !prefetch_secondary_upsert
        {
            if pessimistic_transaction {
                self.scan_latest_with_transaction_overlay(&table)?
            } else if let Some(transaction) = statement_transaction.as_ref() {
                scan_relational_rows_with_limit(transaction.as_ref(), &table, None)?
            } else {
                self.scan_registered_table(&table)?
            }
            .into_iter()
            .map(|(_, row)| {
                let (key, _) = encode_relational_row(&table, &row, flags)?;
                Ok((key.0, row))
            })
            .collect::<SessionResult<HashMap<_, _>>>()?
        } else {
            HashMap::new()
        };
        let mut prefetch_time = prefetch_started.elapsed();
        let mut foreign_key_check_time = std::time::Duration::ZERO;
        let mut stats_before = working_rows.values().cloned().collect::<Vec<_>>();
        let exchange_target = self.insert_exchange_partition_target(&table)?;
        let sharded_row_ids =
            (table.ShardRowIDBits != 0 && !table.PKIsHandle && !table.IsCommonHandle).then(|| {
                let start_ts = statement_transaction.as_ref().map_or_else(
                    || {
                        self.state
                            .borrow()
                            .transaction
                            .as_ref()
                            .map_or(0, |transaction| transaction.StartTS())
                    },
                    |transaction| transaction.StartTS(),
                );
                let step = self.row_id_shard_step();
                let batch_size = if plan.Replace || plan.Ignore || !plan.OnDuplicate.is_empty() {
                    1
                } else {
                    usize::try_from(step).unwrap_or(usize::MAX)
                };
                (start_ts, step, batch_size)
            });
        let mut row_id_shard = 0;
        let mut prepared_rows = Vec::with_capacity(statement.Lists.len());
        for (row_index, expressions) in statement.Lists.iter().enumerate() {
            let row_columns = if statement.Columns.is_empty() && expressions.is_empty() {
                &[][..]
            } else {
                input_columns.as_slice()
            };
            if expressions.len() != row_columns.len() {
                return Err(SessionError::new(
                    "relational INSERT column/value count mismatch",
                ));
            }
            let mut row = HashMap::new();
            for (column, expression) in row_columns.iter().zip(expressions) {
                let column_info = table.Columns.iter().find(|info| info.Name.L == *column);
                let pg_integer_narrowing_assignment = self.sql_dialect()
                    == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        use astersql_parser_mysql::r#type::{TypeLong, TypeLonglong, TypeShort};
                        matches!(
                            (
                                relational_expression_type(expression, &table).GetType(),
                                column.GetType()
                            ),
                            (TypeLong | TypeLonglong, TypeShort) | (TypeLonglong, TypeLong)
                        )
                    });
                let mut value = if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && statement.PostgreSQLOverrideUser
                    && column_info.is_some_and(|column| column.PostgreSQLIdentity.is_some())
                    && !is_typed_literal(expression)
                    && !matches!(
                        expression.Kind,
                        ast::ExprKind::DefaultValue | ast::ExprKind::NamedDefault(_)
                    ) {
                    // USER rewrites the supplied expression to the owned sequence
                    // default. Runtime errors/side effects in that expression must
                    // not run; literal input conversion is still checked below.
                    None
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.FieldType.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Int8)
                    })
                    && relational_expression_type(expression, &table).PostgreSQLArrayElement()
                        == Some(astersql_parser_types::PostgreSQLArrayElement::Int4)
                {
                    // int4 -> int8 preserves array text, shape, lower bounds and NULLs.
                    // Evaluate the source with PG semantics before staging the write,
                    // so an invalid element rejects the entire assignment.
                    self.relational_query_expression_value(expression, &row, None)?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgJson
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgJsonb
                {
                    // JSONB's source output is canonical even when the generic
                    // DML evaluator would otherwise retain the literal spelling.
                    super::pg_jsonb::cast_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgJsonb
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgJson
                {
                    // Assignment uses the same stricter numeric/Unicode domain
                    // and canonicalization as the explicit json-to-jsonb cast.
                    super::pg_jsonb::cast_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgInterval
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDuration
                {
                    pg_time_to_interval_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetFlen(),
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDuration
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgInterval
                {
                    pg_interval_to_time_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDuration
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgTimestampTz
                {
                    self.pg_timestamptz_to_time_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDuration
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDatetime
                {
                    pg_timestamp_to_time_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDatetime
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgTimestampTz
                {
                    self.pg_timestamptz_to_timestamp_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDate
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgTimestampTz
                {
                    self.pg_timestamptz_to_date_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDate
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDatetime
                {
                    pg_timestamp_to_date_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDatetime
                {
                    // The timestamp is a wall clock; resolve its instant using
                    // this session's timezone before storage or typmod rounding.
                    self.pg_timestamptz_relational_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(
                            column.GetType(),
                            astersql_parser_mysql::r#type::TypeDatetime
                                | astersql_parser_mysql::r#type::TypePgTimestampTz
                        )
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDate
                {
                    let column = column_info.unwrap();
                    let wall = pg_date_to_timestamp_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column.GetDecimal(),
                    )?;
                    if column.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz {
                        self.pg_timestamptz_relational_value(wall, column.GetDecimal())?
                    } else {
                        wall
                    }
                } else if matches!(
                    &expression.Kind,
                    ast::ExprKind::DefaultValue | ast::ExprKind::NamedDefault(_)
                ) {
                    column_info
                        .map(|column| self.insert_column_default(column))
                        .transpose()?
                        .flatten()
                } else if plan.Ignore
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeEnum
                    })
                    && literal(expression).ok().as_deref() == Some("0")
                {
                    Some(String::new())
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        astersql_parser_mysql::util::IsIntegerType(column.GetType())
                            && astersql_parser_mysql::r#type::HasUnsignedFlag(column.GetFlag())
                    })
                {
                    // The explicit shared unsigned target owns the domain; the
                    // PostgreSQL result OID alone never implies unsigned input.
                    let value = relational_expression_value(expression, &row)?;
                    if let Some(text) = &value {
                        let column = column_info.unwrap();
                        let maximum = match column.GetType() {
                            1 => u64::from(u8::MAX),
                            2 => u64::from(u16::MAX),
                            9 => 0x00ff_ffff,
                            3 => u64::from(u32::MAX),
                            _ => u64::MAX,
                        };
                        if !text.parse::<u64>().is_ok_and(|value| value <= maximum) {
                            let error = astersql_types::pg_numeric::PgNumericError::OutOfRange;
                            return Err(SessionError::with_source(
                                error.to_string(),
                                astersql_errors::SharedError::new(error),
                            ));
                        }
                    }
                    value
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && table.PostgreSQLNumericText
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeNewDecimal
                    })
                {
                    pg_numeric_source_value(
                        expression,
                        relational_expression_value(expression, &row)?,
                        &column_info.unwrap().FieldType,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(column.FieldType.PostgreSQLTextOid(), Some(1042 | 1043))
                            || ((column.FieldType.PostgreSQLTextOid() == Some(25)
                                || (column.GetType() == astersql_parser_mysql::r#type::TypeBlob
                                    && column.GetCharset() != "binary"))
                                && (relational_expression_type(expression, &table)
                                    .PostgreSQLTextOid()
                                    == Some(1042)
                                    || matches!(
                                        relational_expression_type(expression, &table).GetType(),
                                        astersql_parser_mysql::r#type::TypeNewDecimal
                                            | astersql_parser_mysql::r#type::TypeDouble
                                            | astersql_parser_mysql::r#type::TypeDate
                                            | astersql_parser_mysql::r#type::TypeDuration
                                            | astersql_parser_mysql::r#type::TypeDatetime
                                            | astersql_parser_mysql::r#type::TypePgTimestampTz
                                            | astersql_parser_mysql::r#type::TypePgInterval
                                            | astersql_parser_mysql::r#type::TypePgUuid
                                            | astersql_parser_mysql::r#type::TypePgJson
                                            | astersql_parser_mysql::r#type::TypePgJsonb
                                    )
                                    || relational_expression_type(expression, &table)
                                        .PostgreSQLArrayElement()
                                        == Some(
                                            astersql_parser_types::PostgreSQLArrayElement::Int4,
                                        )
                                    || relational_expression_type(expression, &table).GetFlag()
                                        & astersql_parser_mysql::r#type::IsBooleanFlag
                                        != 0
                                    || super::relational_value::pg_bytea_text_pair(
                                        &relational_expression_type(expression, &table),
                                        &column.FieldType,
                                    )))
                    })
                {
                    // Stored text columns use the shared nonbinary BLOB type.
                    // Numeric/float8 output must retain its PG formatting and special values,
                    // including UPDATE expressions unsupported by the MySQL evaluator.
                    let mut target = column_info.unwrap().FieldType.clone();
                    if target.PostgreSQLTextOid().is_none() {
                        target.SetPostgreSQLTextOid(25);
                        target.SetFlen(-1);
                    }
                    let value = if relational_expression_type(expression, &table)
                        .PostgreSQLArrayElement()
                        == Some(astersql_parser_types::PostgreSQLArrayElement::Int4)
                        || matches!(
                            relational_expression_type(expression, &table).GetType(),
                            astersql_parser_mysql::r#type::TypeDate
                                | astersql_parser_mysql::r#type::TypeDuration
                                | astersql_parser_mysql::r#type::TypeDatetime
                                | astersql_parser_mysql::r#type::TypePgTimestampTz
                                | astersql_parser_mysql::r#type::TypePgInterval
                                | astersql_parser_mysql::r#type::TypePgUuid
                                | astersql_parser_mysql::r#type::TypePgJson
                                | astersql_parser_mysql::r#type::TypePgJsonb
                        ) {
                        self.relational_query_expression_value(expression, &row, None)?
                    } else {
                        relational_expression_value(expression, &row)?
                    };
                    let value = if relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgInterval
                    {
                        self.pg_interval_output(value)?
                    } else {
                        value
                    };
                    pg_text_relational_cast(expression, &row, value, &target, false)?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(
                            column.GetType(),
                            astersql_parser_mysql::r#type::TypeShort
                                | astersql_parser_mysql::r#type::TypeLong
                                | astersql_parser_mysql::r#type::TypeLonglong
                        ) && !astersql_parser_mysql::r#type::HasUnsignedFlag(column.GetFlag())
                    })
                    && (relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeNewDecimal
                        || (matches!(
                            column_info.unwrap().GetType(),
                            astersql_parser_mysql::r#type::TypeShort
                                | astersql_parser_mysql::r#type::TypeLong
                                | astersql_parser_mysql::r#type::TypeLonglong
                        ) && relational_expression_type(expression, &table).GetType()
                            == astersql_parser_mysql::r#type::TypeFloat)
                        || (matches!(
                            column_info.unwrap().GetType(),
                            astersql_parser_mysql::r#type::TypeShort
                                | astersql_parser_mysql::r#type::TypeLong
                                | astersql_parser_mysql::r#type::TypeLonglong
                        ) && relational_expression_type(expression, &table).GetType()
                            == astersql_parser_mysql::r#type::TypeDouble))
                {
                    // PG numeric/float4-to-integer and float8-to-integer assignments use the explicit
                    // cast's source-specific rounding and target range check.
                    pg_integer_relational_value(
                        expression,
                        self.relational_query_expression_value(expression, &row, None)?,
                        match column_info.unwrap().GetType() {
                            astersql_parser_mysql::r#type::TypeShort => {
                                ast::CastFunctionType::PostgreSQLInt2
                            }
                            astersql_parser_mysql::r#type::TypeLong => {
                                ast::CastFunctionType::PostgreSQLInt4
                            }
                            _ => ast::CastFunctionType::PostgreSQLInt8,
                        },
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(
                            column.GetType(),
                            astersql_parser_mysql::r#type::TypeFloat
                                | astersql_parser_mysql::r#type::TypeDouble
                        )
                    })
                    && (relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeNewDecimal
                        || (column_info.unwrap().GetType()
                            == astersql_parser_mysql::r#type::TypeDouble
                            && relational_expression_type(expression, &table).GetType()
                                == astersql_parser_mysql::r#type::TypeFloat)
                        || (column_info.unwrap().GetType()
                            == astersql_parser_mysql::r#type::TypeFloat
                            && relational_expression_type(expression, &table).GetType()
                                == astersql_parser_mysql::r#type::TypeDouble))
                {
                    // Apply PG numeric rounding, float8 narrowing or float4 widening before
                    // shared storage conversion can apply MySQL coercion.
                    let value = self.relational_query_expression_value(expression, &row, None)?;
                    if column_info.unwrap().GetType() == astersql_parser_mysql::r#type::TypeFloat {
                        pg_float4_relational_value(expression, value)?
                    } else {
                        pg_float8_relational_value(expression, value)?
                    }
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && statement.PostgreSQLOverrideUser
                    && column_info.is_some_and(|column| column.PostgreSQLIdentity.is_some())
                {
                    // Keep literal input conversion diagnostics even when USER
                    // discards the value; shared literal coercion is MySQL-specific.
                    self.relational_query_expression_value(expression, &row, None)?
                } else if pg_integer_narrowing_assignment {
                    // Bound integer parameters may become literals. Preserve their
                    // source value until the PG target range check below.
                    self.relational_query_expression_value(expression, &row, None)?
                } else if let Some(column_info) =
                    column_info.filter(|_| is_typed_literal(expression))
                {
                    match typed_literal_to_runtime_value_with_warning(
                        expression,
                        column_info,
                        flags,
                    ) {
                        Ok((value, conversion_was_truncated)) => {
                            if conversion_was_truncated {
                                let literal = literal(expression)?;
                                let message = if from_select {
                                    format!("Truncated incorrect DOUBLE value: '{literal}'")
                                } else {
                                    let type_name = astersql_parser_types::TypeToStr(
                                        column_info.GetType(),
                                        &column_info.GetCharset(),
                                    );
                                    format!(
                                        "Incorrect {type_name} value: '{literal}' for column '{}' at row {}",
                                        column_info.Name.O,
                                        row_index + 1
                                    )
                                };
                                self.set_warning_with_code(
                                    if from_select { 1292 } else { 1366 },
                                    message,
                                );
                            }
                            value
                        }
                        Err(_error) if plan.Ignore => {
                            let literal = literal(expression)?;
                            if let Some(value) =
                                ignored_integer_overflow_value(column_info, &literal)
                            {
                                self.set_warning_with_code(
                                    1264,
                                    format!(
                                        "Out of range value for column '{}' at row {}",
                                        column_info.Name.O,
                                        row_index + 1
                                    ),
                                );
                                row.insert(column.clone(), Some(value));
                                continue;
                            }
                            let message = if from_select {
                                format!("Truncated incorrect DOUBLE value: '{literal}'")
                            } else {
                                let type_name = astersql_parser_types::TypeToStr(
                                    column_info.GetType(),
                                    &column_info.GetCharset(),
                                );
                                format!(
                                    "Incorrect {type_name} value: '{literal}' for column '{}' at row {}",
                                    column_info.Name.O,
                                    row_index + 1
                                )
                            };
                            self.set_warning_with_code(
                                if from_select { 1292 } else { 1366 },
                                message,
                            );
                            Some("0".to_owned())
                        }
                        Err(error) => return Err(error),
                    }
                } else if matches!(expression.Kind, ast::ExprKind::Function { .. })
                    || (self.sql_dialect() == ast::SqlDialect::PostgreSQL
                        && expression_contains_cast(expression))
                {
                    match relational_expression_value(expression, &row) {
                        Ok(value) => value,
                        Err(error) if plan.Ignore => {
                            self.set_warning_with_code(1292, error.to_string());
                            Some("0".to_owned())
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    match crate::dml_runtime::EvalExpr(expression, &row, None) {
                        Ok(value) => value,
                        Err(error) if plan.Ignore => {
                            self.set_warning_with_code(1292, error.to_string());
                            Some("0".to_owned())
                        }
                        Err(error) => return Err(error),
                    }
                };
                if column_info.is_some_and(|column| {
                    column.GetType() == astersql_parser_mysql::r#type::TypeJSON
                }) && let Some(runtime_value) = value.as_deref()
                {
                    let temporal_kind = match &expression.Kind {
                        ast::ExprKind::Function { FnName, .. }
                            if FnName.L.eq_ignore_ascii_case("date") =>
                        {
                            Some("DATE")
                        }
                        ast::ExprKind::Cast { Tp, .. } => match Tp.GetType() {
                            astersql_parser_mysql::r#type::TypeDate => Some("DATE"),
                            astersql_parser_mysql::r#type::TypeDatetime
                            | astersql_parser_mysql::r#type::TypeTimestamp => Some("DATETIME"),
                            astersql_parser_mysql::r#type::TypeDuration => Some("TIME"),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(kind) = temporal_kind {
                        value = Some(
                            serde_json::to_string(&format!(
                                "__ASTER_TEMPORAL_{kind}__:{runtime_value}"
                            ))
                            .map_err(|error| session_error("encode JSON temporal", error))?,
                        );
                    }
                }
                if plan.Ignore
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeEnum
                    })
                    && value.as_deref() == Some("0")
                {
                    value = Some(String::new());
                }
                if value.is_none()
                    && matches!(
                        expression.Kind,
                        ast::ExprKind::DefaultValue | ast::ExprKind::NamedDefault(_)
                    )
                    && column_info.is_some_and(|column| {
                        !strict_sql_mode
                            && column.GetType()
                                == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32
                            && astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag())
                            && column.GetDefaultValue().is_none()
                    })
                {
                    value = Some("[]".to_owned());
                }
                if let (Some(column_info), Some(runtime_value)) = (column_info, value.as_deref())
                    && column_info.GetType() == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32
                {
                    let vector = astersql_types::vector::ParseVectorFloat32(runtime_value)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    vector
                        .CheckDimsFitColumn(column_info.GetFlen() as i32)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    value = Some(vector.String());
                }
                if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && statement.PostgreSQLOverrideUser
                    && column_info.is_some_and(|column| column.PostgreSQLIdentity.is_some())
                    && !matches!(
                        expression.Kind,
                        ast::ExprKind::DefaultValue | ast::ExprKind::NamedDefault(_)
                    )
                {
                    // Validate supplied literals before allocating the owned
                    // sequence. Rewritten expressions and NULL carry no value
                    // here and do not trigger NOT NULL validation.
                    let column = column_info.unwrap();
                    let check = match column.GetType() {
                        astersql_parser_mysql::r#type::TypeShort => {
                            astersql_expression::pg_cast_int2(value.as_deref()).map(|_| ())
                        }
                        astersql_parser_mysql::r#type::TypeLong => {
                            astersql_expression::pg_cast_int4(value.as_deref()).map(|_| ())
                        }
                        _ => astersql_expression::pg_cast_int8(value.as_deref()).map(|_| ()),
                    };
                    check.map_err(|error| {
                        SessionError::with_source(
                            error.to_string(),
                            astersql_errors::SharedError::new(error),
                        )
                    })?;
                    value = self.insert_column_default(column)?;
                }
                if value.is_none() {
                    if let Some(column_info) =
                        table.Columns.iter().find(|info| info.Name.L == *column)
                    {
                        let auto_generated = table
                            .GetAutoIncrementColInfo()
                            .is_some_and(|auto| auto.ID == column_info.ID)
                            || (table.ContainsAutoRandomBits()
                                && table
                                    .GetPkColInfo()
                                    .is_some_and(|primary| primary.ID == column_info.ID));
                        if !auto_generated
                            && astersql_parser_mysql::r#type::HasNotNullFlag(column_info.GetFlag())
                        {
                            let message = format!("Column '{}' cannot be null", column_info.Name.O);
                            if plan.Ignore {
                                self.set_warning_with_code(1048, message);
                                value = Some(ignored_not_null_value(column_info));
                            } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
                                return Err(super::query::pg_union_error(&message, "23502"));
                            } else {
                                return Err(SessionError::new(message));
                            }
                        }
                    }
                }
                // PG integer narrowing assignments report target overflow before
                // storing a row; shared MySQL conversion must not clamp the source.
                if pg_integer_narrowing_assignment {
                    let check = if column_info.unwrap().GetType()
                        == astersql_parser_mysql::r#type::TypeShort
                    {
                        astersql_expression::pg_cast_int2(value.as_deref()).map(|_| ())
                    } else {
                        astersql_expression::pg_cast_int4(value.as_deref()).map(|_| ())
                    };
                    check.map_err(|error| {
                        SessionError::with_source(
                            error.to_string(),
                            astersql_errors::SharedError::new(error),
                        )
                    })?;
                }
                if self.sql_dialect() == ast::SqlDialect::MySQL
                    && let Some(column) = column_info
                    && column.GetType() == astersql_parser_mysql::r#type::TypeTimestamp
                    && !from_select
                    && is_typed_literal(expression)
                    && let Some(text) = value.as_deref()
                {
                    value = Some(super::mysql_timestamp::timestamp_for_storage(
                        text,
                        column.GetDecimal(),
                        *self.time_zone.borrow(),
                    )?);
                }
                row.insert(column.clone(), value);
            }
            for column in table
                .Columns
                .iter()
                .filter(|column| column.State == astersql_meta_model::StatePublic)
            {
                if row.contains_key(&column.Name.L)
                    || column.IsGenerated()
                    || table
                        .GetAutoIncrementColInfo()
                        .is_some_and(|auto| auto.ID == column.ID)
                    || (table.ContainsAutoRandomBits()
                        && table.GetPkColInfo().is_some_and(|pk| pk.ID == column.ID))
                {
                    continue;
                }
                let mut value = if (strict_sql_mode
                    || self.sql_dialect() == ast::SqlDialect::PostgreSQL)
                    && column.PostgreSQLIdentity.is_none()
                    && column.GetDefaultValue().is_none()
                    && !column.DefaultIsExpr
                {
                    None
                } else {
                    self.insert_column_default(column)?
                }
                .or_else(|| {
                    (!strict_sql_mode
                        && self.sql_dialect() != ast::SqlDialect::PostgreSQL
                        && column.GetType() == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32
                        && astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag())
                        && column.GetDefaultValue().is_none())
                    .then(|| "[]".to_owned())
                });
                if value.is_none()
                    && !strict_sql_mode
                    && self.sql_dialect() != ast::SqlDialect::PostgreSQL
                    && astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag())
                {
                    value = Some("0".to_owned());
                }
                if let Some(runtime_value) = value.as_deref()
                    && column.GetType() == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32
                {
                    let vector = astersql_types::vector::ParseVectorFloat32(runtime_value)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    vector
                        .CheckDimsFitColumn(column.GetFlen() as i32)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    value = Some(vector.String());
                }
                if value.is_none()
                    && astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag())
                {
                    let message = format!("Field '{}' doesn't have a default value", column.Name.O);
                    if plan.Ignore {
                        self.set_warning_with_code(1364, message);
                        value = Some("0".to_owned());
                    } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
                        return Err(super::query::pg_union_error(&message, "23502"));
                    } else {
                        return Err(SessionError::new(message));
                    }
                }
                row.insert(column.Name.L.clone(), value);
            }
            let mut candidate_insert_id = None;
            let auto_increment_column = table.GetAutoIncrementColInfo();
            let auto_random_column = table
                .ContainsAutoRandomBits()
                .then(|| table.GetPkColInfo())
                .flatten();
            let mut auto_columns = Vec::new();
            if let Some(column) = auto_increment_column {
                auto_columns.push((column, false));
            }
            if let Some(column) = auto_random_column
                && auto_increment_column.is_none_or(|auto| auto.ID != column.ID)
            {
                auto_columns.push((column, true));
            }
            for (auto_column, is_auto_random) in auto_columns {
                let explicit_value = row
                    .get(&auto_column.Name.L)
                    .and_then(Option::as_ref)
                    .cloned();
                if is_auto_random
                    && explicit_value.is_some()
                    && !self.state.borrow().allow_auto_random_explicit_insert
                {
                    return Err(SessionError::new(
                        "[ddl:8216]Invalid auto random: Explicit insertion on auto_random column \
                         is disabled. Try to set @@allow_auto_random_explicit_insert = true.",
                    ));
                }
                let explicit_is_negative = explicit_value.as_deref().is_some_and(|value| {
                    value
                        .parse::<i128>()
                        .is_ok_and(|parsed| parsed.is_negative())
                });
                let retry_id = if !is_auto_random && explicit_value.is_none() {
                    self.state.borrow_mut().retry_auto_increment_ids.pop_front()
                } else {
                    None
                };
                if let Some(retry_id) = retry_id {
                    row.insert(auto_column.Name.L.clone(), Some(retry_id.to_string()));
                } else if !explicit_is_negative {
                    if !is_auto_random
                        && explicit_value.is_none()
                        && table.AutoIDCache == 1
                        && astersql_testkit_testfailpoint::eval_bool(
                            "github.com/pingcap/tidb/pkg/autoid_service/mockErr",
                        )
                    {
                        return Err(SessionError::new("auto increment action failed"));
                    }
                    let explicit = explicit_value
                        .as_deref()
                        .filter(|value| *value != "0" || no_auto_value_on_zero)
                        .map(|value| -> SessionResult<u64> {
                            if let Ok(integer) = value.parse::<u64>() {
                                return Ok(integer);
                            }
                            let numeric = value
                                .parse::<f64>()
                                .map_err(|error| session_error("parse explicit auto ID", error))?;
                            if !numeric.is_finite() || numeric.is_sign_negative() {
                                return Err(SessionError::new("parse explicit auto ID"));
                            }
                            Ok(numeric.round() as u64)
                        })
                        .transpose()?;
                    let (increment, offset) = {
                        let state = self.state.borrow();
                        (state.auto_increment_increment, state.auto_increment_offset)
                    };
                    let (mut allocated, rebased) = self.allocate_runtime_auto_id(
                        table.ID,
                        explicit,
                        if is_auto_random { 1 } else { 0 },
                        if is_auto_random { 1 } else { increment },
                        if is_auto_random { 1 } else { offset },
                    )?;
                    if explicit.is_some() {
                        if rebased {
                            rebase_count += 1;
                        }
                    } else {
                        alloc_count += 1;
                    }
                    if is_auto_random && explicit.is_none() {
                        let available_bits = if table.IsAutoRandomBitColUnsigned() {
                            64_u32
                        } else {
                            63_u32
                        };
                        let incremental_bits =
                            available_bits.saturating_sub(table.AutoRandomBits as u32);
                        let mask = if incremental_bits == 64 {
                            u64::MAX
                        } else {
                            (1_u64 << incremental_bits) - 1
                        };
                        if allocated > mask {
                            return Err(SessionError::new(
                                "[autoid:8211]Failed to read auto-random value from storage engine",
                            ));
                        }
                        let shard_bits = table.AutoRandomBits.min(16) as u32;
                        let shard = allocated
                            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                            .rotate_left(17)
                            >> (64 - shard_bits);
                        allocated = (shard << incremental_bits) | (allocated & mask);
                    }
                    // LAST_INSERT_ID() changes only when the server allocated the
                    // value; explicitly supplied AUTO_INCREMENT values merely
                    // rebase the allocator.
                    if !is_auto_random && explicit.is_none() {
                        candidate_insert_id = Some(allocated);
                    }
                    if explicit.is_none() {
                        row.insert(auto_column.Name.L.clone(), Some(allocated.to_string()));
                    }
                }
            }
            if !table.PKIsHandle && !table.IsCommonHandle {
                let (mut handle, _) = self.allocate_runtime_auto_id(table.ID, None, 2, 1, 1)?;
                if let Some((start_ts, step, batch_size)) = sharded_row_ids {
                    let shard_bits = table.ShardRowIDBits.min(15) as u32;
                    let incremental_bits = 63_u32.saturating_sub(shard_bits);
                    let incremental_mask = (1_u64 << incremental_bits) - 1;
                    if handle > incremental_mask {
                        return Err(SessionError::new(
                            "[autoid:1467]Failed to read auto-increment value from storage engine",
                        ));
                    }
                    if row_index % batch_size == 0 {
                        let count = batch_size.min(statement.Lists.len() - row_index);
                        row_id_shard = self.allocate_row_id_shard(start_ts, step, count as u64);
                    }
                    let shard = row_id_shard >> (64 - shard_bits);
                    handle = (shard << incremental_bits) | handle;
                }
                row.insert("_tidb_rowid".to_owned(), Some(handle.to_string()));
            }
            self.evaluate_ordinary_generated_columns(&table, &mut row)?;
            if from_select && let Some((partitioned, partition_id)) = &exchange_target {
                Self::check_insert_row_for_exchange_partition(
                    partitioned,
                    *partition_id,
                    table.ID,
                    &row,
                )?;
            }
            // PG CHECK validates each candidate before conflict arbitration and
            // before any statement writes. UNKNOWN satisfies CHECK; FALSE does not.
            // Reuse the same expression evaluator as generated columns.
            if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
                pg_conflict_check_constraints(&table, &row)?;
            }
            prepared_rows.push((row, candidate_insert_id, row_columns.to_vec()));
        }
        let (mut rows, prepared_metadata): (Vec<_>, Vec<_>) = prepared_rows
            .into_iter()
            .map(|(row, id, columns)| (Some(row), (id, columns)))
            .unzip();
        self.fill_embedding_generated_rows(
            &table,
            &mut rows,
            plan.Ignore,
            embedding_load_row_count,
        )?;
        if !from_select && let Some((partitioned, partition_id)) = &exchange_target {
            for row in rows.iter().flatten() {
                Self::check_insert_row_for_exchange_partition(
                    partitioned,
                    *partition_id,
                    table.ID,
                    row,
                )?;
            }
        }
        if prefetch_secondary_upsert {
            let started = std::time::Instant::now();
            let mut keys = Vec::new();
            for row in rows.iter().filter_map(Option::as_ref) {
                keys.push(encode_relational_row(&table, row, flags)?.0);
                keys.extend(
                    encode_relational_unique_index_entries(&table, row, flags)?
                        .into_iter()
                        .map(|(key, _, _)| key),
                );
            }
            let transaction = statement_transaction
                .as_ref()
                .expect("UPSERT unique-key prefetch requires an autocommit transaction");
            transaction
                .BatchGet(&kv::Context::default(), &keys, &[])
                .map_err(|error| session_error("batch read UPSERT duplicate keys", error))?;
            // Keep the existing full conflict view: UPDATE expressions can
            // change a unique value to one absent from the incoming VALUES.
            working_rows = scan_relational_rows_with_limit(transaction.as_ref(), &table, None)?
                .into_iter()
                .map(|(_, row)| {
                    let (key, _) = encode_relational_row(&table, &row, flags)?;
                    Ok((key.0, row))
                })
                .collect::<SessionResult<HashMap<_, _>>>()?;
            stats_before = working_rows.values().cloned().collect();
            prefetch_time += started.elapsed();
        }
        if point_prefetch_clustered_upsert {
            let keys = rows
                .iter()
                .filter_map(Option::as_ref)
                .map(|row| encode_relational_row(&table, row, flags).map(|(key, _)| key))
                .collect::<SessionResult<Vec<_>>>()?;
            let transaction = statement_transaction
                .as_ref()
                .expect("clustered UPSERT point prefetch requires an autocommit transaction");
            let values = transaction
                .BatchGet(&kv::Context::default(), &keys, &[])
                .map_err(|error| session_error("batch read clustered UPSERT rows", error))?;
            let fields: HashMap<i64, Box<astersql_tablecodec::types::FieldType>> = table
                .Columns
                .iter()
                .map(|column| (column.ID, Box::new(column.FieldType.clone())))
                .collect();
            for key in keys {
                let Some(value) = values.get(&kv::KeyMapName(key.as_ref())) else {
                    continue;
                };
                let (_, handle) = astersql_tablecodec::DecodeRecordKey(
                    astersql_tablecodec::kv::Key(key.0.clone()),
                )
                .map_err(|error| session_error("decode clustered UPSERT row key", error))?;
                let (_, row) =
                    decode_relational_row_value(&table, &fields, handle.as_ref(), &value.Value)?;
                working_rows.insert(key.0, row);
            }
        }
        for (row, (candidate_insert_id, row_columns)) in rows.into_iter().zip(prepared_metadata) {
            let mut row = row.expect("INSERT prepared a non-nil row before embedding evaluation");
            if let Some(value) = Self::unmatched_range_partition_value(&table, &row) {
                let message = format!("Table has no partition for value {value}");
                if plan.Ignore {
                    self.set_warning_with_code(1526, message);
                    continue;
                }
                return Err(SessionError::new(message));
            }
            if let Some(message) = Self::unmatched_list_partition_warning(&table, &row) {
                if plan.Ignore {
                    self.set_warning_with_code(1526, message);
                    continue;
                }
                return Err(SessionError::new(message));
            }
            let (key, value) = self.encode_relational_row_for_write(&table, &row, flags)?;
            // Go InsertValues.removeRow compares table columns as binary datums;
            // the hidden handle of a nonclustered primary key is not a column.
            let unchanged = |existing: &HashMap<String, Option<String>>| {
                table
                    .Columns
                    .iter()
                    .all(|column| existing.get(&column.Name.L) == row.get(&column.Name.L))
            };
            let mut unchanged_row = if plan.Replace {
                working_rows
                    .get_key_value(&key.0)
                    .filter(|(_, existing)| unchanged(existing))
            } else {
                None
            };
            let mut replaced_unique_keys = BTreeSet::new();
            let mut replaced_rows = Vec::new();
            if plan.Replace {
                for index in table
                    .Indices
                    .iter()
                    .filter(|index| index.Unique && index.State == astersql_meta_model::StatePublic)
                {
                    if !index.ConditionExprString.is_empty() {
                        let condition =
                            crate::dml_runtime::ParseGeneratedExpr(&index.ConditionExprString)?;
                        if !row_matches_simple_where(&row, &condition) {
                            continue;
                        }
                    }
                    let incoming = index
                        .Columns
                        .iter()
                        .map(|column| row.get(&column.Name.L).cloned().flatten())
                        .collect::<Option<Vec<_>>>();
                    let Some(incoming) = incoming else {
                        continue;
                    };
                    if plan.Replace && !index.Primary {
                        for values in relational_index_value_rows(&table, index, &row, flags)? {
                            let (index_key, _) = encode_relational_index_value_row(
                                &table, index, &row, flags, values,
                            )?;
                            let dangling_value = self.read_raw_kv(index_key)?;
                            let dangling = dangling_value.is_some()
                                && !working_rows.values().any(|existing_row| {
                                    index.Columns.iter().all(|column| {
                                        existing_row.get(&column.Name.L) == row.get(&column.Name.L)
                                    })
                                });
                            if dangling {
                                let handle = astersql_tablecodec::DecodeHandleInIndexValue(
                                    dangling_value.expect("dangling index value was present"),
                                )
                                .map_err(|error| {
                                    session_error("decode dangling index handle", error)
                                })?
                                .ok_or_else(|| {
                                    SessionError::new("dangling unique index has no row handle")
                                })?;
                                return Err(SessionError::new(format!(
                                    "can not be duplicated row, due to old row not found. handle {} not found",
                                    handle.String()
                                )));
                            }
                        }
                    }
                    for (existing_key, existing_row) in &working_rows {
                        if !index.ConditionExprString.is_empty() {
                            let condition =
                                crate::dml_runtime::ParseGeneratedExpr(&index.ConditionExprString)?;
                            if !row_matches_simple_where(existing_row, &condition) {
                                continue;
                            }
                        }
                        let existing = index
                            .Columns
                            .iter()
                            .map(|column| existing_row.get(&column.Name.L).cloned().flatten())
                            .collect::<Option<Vec<_>>>();
                        if existing.as_ref() == Some(&incoming) {
                            if unchanged(existing_row) {
                                unchanged_row = Some((existing_key, existing_row));
                            }
                            replaced_unique_keys.insert(existing_key.clone());
                        }
                    }
                }
                if let Some((existing_key, existing_row)) = unchanged_row {
                    affected_rows += 1;
                    // The stored key retains the physical partition and the original
                    // handle, even when REPLACE found the row by a unique index.
                    if pessimistic_transaction {
                        unchanged_record_keys.push(existing_key.clone());
                    }
                    unchanged_lock_rows.push(existing_row.clone());
                    continue;
                }
                for existing_key in &replaced_unique_keys {
                    if let Some(existing_row) = working_rows.remove(existing_key) {
                        if let Some(mlog) = &mlog {
                            mlog.append(
                                &table,
                                &existing_row,
                                astersql_table::mview_log::MLogDMLType::Update,
                                -1,
                                &mut mutations,
                            )?;
                        }
                        replaced_rows.push(existing_row.clone());
                        mutations.extend(relational_index_mutations(
                            &table,
                            Some(&existing_row),
                            None,
                            flags,
                        )?);
                    }
                    mutations.push((kv::Key(existing_key.clone()), None));
                }
                if !replaced_rows.is_empty() {
                    let replacement_rows = vec![row.clone(); replaced_rows.len()];
                    self.validate_restrict_foreign_key_updates(
                        &table,
                        &replaced_rows,
                        &replacement_rows,
                    )?;
                }
            }

            if pessimistic_transaction {
                self.acquire_row_lock(
                    RuntimeRowLockKey {
                        domain_id: Arc::as_ptr(&self.domain) as usize,
                        key: key.0.clone(),
                    },
                    false,
                    None,
                    false,
                )?;
            }
            if pessimistic_transaction && pg_arbiter.is_some() {
                // Both conflict actions must decide after the unique-key owner finishes.
                // The mutation path locks these same keys, but waiting there is
                // too late: arbitration would still use the pre-wait row view.
                let domain_id = Arc::as_ptr(&self.domain) as usize;
                self.acquire_row_locks(
                    unique_lock_keys_for_rows(&table, [&row])
                        .into_iter()
                        .map(|key| RuntimeRowLockKey { domain_id, key })
                        .collect(),
                    false,
                    None,
                    false,
                )?;
                working_rows = self
                    .scan_latest_with_transaction_overlay(&table)?
                    .into_iter()
                    .map(|(_, row)| {
                        let (key, _) = encode_relational_row(&table, &row, flags)?;
                        Ok((key.0, row))
                    })
                    .collect::<SessionResult<HashMap<_, _>>>()?;
                // Earlier VALUES candidates are not applied until the whole
                // statement validates. Retain their uniqueness conflicts too.
                // A preceding candidate may have moved a primary key. Do not
                // resurrect its old record when refreshing the committed view.
                for (key, value) in &mutations {
                    if value.is_none() {
                        working_rows.remove(&key.0);
                    }
                }
                for inserted in &lock_rows {
                    let (key, _) = encode_relational_row(&table, inserted, flags)?;
                    working_rows.insert(key.0, inserted.clone());
                }
            }
            let committed_exists = if skip_committed_primary_key_check {
                false
            } else if pessimistic_transaction {
                let runtime_key = RuntimeRowLockKey {
                    domain_id: Arc::as_ptr(&self.domain) as usize,
                    key: key.0.clone(),
                };
                if self
                    .state
                    .borrow()
                    .transaction_write_keys
                    .contains(&runtime_key)
                {
                    self.read_raw_kv(key.clone())?.is_some()
                } else {
                    self.read_latest_raw_kv(key.clone())?.is_some()
                }
            } else if let Some(transaction) = statement_transaction.as_ref() {
                match transaction.Get(&kv::Context::default(), key.clone(), &[]) {
                    Ok(_) => true,
                    Err(error) if kv::IsErrNotFound(&error) => false,
                    Err(error) => {
                        return Err(session_error("read relational KV", error));
                    }
                }
            } else {
                self.read_raw_kv(key.clone())?.is_some()
            };
            let removed_by_pg_candidate = pg_assignments.is_some()
                && mutations
                    .iter()
                    .rev()
                    .find(|(pending_key, _)| pending_key == &key)
                    .is_some_and(|(_, value)| value.is_none());
            let existing = working_rows.contains_key(&key.0)
                || (committed_exists
                    && !replaced_unique_keys.contains(&key.0)
                    && !removed_by_pg_candidate);
            if let Some((primary, arbiters)) = &pg_arbiter {
                let conflict_key = if *primary && existing {
                    Some(key.0.clone())
                } else {
                    Self::relational_unique_conflict(arbiters, &working_rows, &row, flags, None)?
                        .map(|(key, _)| key)
                };
                if let Some(conflict_key) = conflict_key {
                    if let Some(assignments) = &pg_assignments {
                        // Check before WHERE: a row already written by this statement
                        // cannot be revisited, even if this action would be skipped.
                        // Skipped actions leave no marker; successful writes mark below.
                        if pg_updated_keys.contains(&conflict_key) {
                            return Err(super::query::pg_union_error(
                                "ON CONFLICT DO UPDATE command cannot affect row a second time",
                                "21000",
                            ));
                        }
                        let original =
                            working_rows.get(&conflict_key).cloned().ok_or_else(|| {
                                SessionError::new("conflicting PostgreSQL row was not decoded")
                            })?;
                        let mut scope = original.clone();
                        for (name, value) in &original {
                            scope.insert(format!("{target_alias}.{name}"), value.clone());
                        }
                        for (name, value) in &row {
                            scope.insert(format!("excluded.{name}"), value.clone());
                        }
                        // Keep type identity alongside the qualified value slots. Without
                        // these bindings, integer division can take the MySQL NULL path.
                        let mut expression_table = table.clone();
                        for prefix in [target_alias, "excluded"] {
                            for column in &table.Columns {
                                let mut bound = column.clone();
                                bound.Name = ast::NewCIStr(format!("{prefix}.{}", column.Name.L));
                                expression_table.Columns.push(bound);
                            }
                        }
                        let expression_types = PgCastTable::enter_table(&expression_table);
                        // The action condition sees the old row and defaulted
                        // candidate. FALSE/UNKNOWN must not evaluate SET or emit a row.
                        if let Some(predicate) = &pg_update_predicate {
                            let value = relational_expression_value(predicate, &scope)?;
                            if relational_truth(value.as_deref()) != Some(true) {
                                continue;
                            }
                        }
                        let mut updated = original.clone();
                        // All RHS expressions see the same old row and defaulted candidate.
                        for (name, expression) in assignments {
                            updated.insert(
                                name.clone(),
                                relational_expression_value(expression, &scope)?,
                            );
                        }
                        drop(expression_types);
                        for column in &table.Columns {
                            if updated.get(&column.Name.L).is_none_or(Option::is_none)
                                && astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag())
                            {
                                return Err(super::query::pg_union_error(
                                    "NULL in conflict update violates NOT NULL",
                                    "23502",
                                ));
                            }
                        }
                        self.evaluate_generated_columns(&table, &mut updated)?;
                        pg_conflict_check_constraints(&table, &updated)?;
                        let (updated_key, updated_value) =
                            self.encode_relational_row_for_write(&table, &updated, flags)?;
                        if updated_key.0 != conflict_key
                            && working_rows.contains_key(&updated_key.0)
                        {
                            return Err(duplicate_primary_key_error(&table, &updated));
                        }
                        Self::relational_unique_conflict(
                            &table,
                            &working_rows,
                            &updated,
                            flags,
                            Some(&conflict_key),
                        )?
                        .map_or(Ok(()), |(_, message)| Err(SessionError::new(message)))?;
                        updated_before.push(original.clone());
                        updated_after.push(updated.clone());
                        if updated_key.0 != conflict_key {
                            working_rows.remove(&conflict_key);
                            mutations.push((kv::Key(conflict_key), None));
                        }
                        mutations.extend(relational_index_mutations(
                            &table,
                            Some(&original),
                            Some(&updated),
                            flags,
                        )?);
                        pg_updated_keys.insert(updated_key.0.clone());
                        working_rows.insert(updated_key.0.clone(), updated.clone());
                        lock_rows.push(updated);
                        mutations.push((updated_key, Some(updated_value)));
                        affected_rows += 1;
                    }
                    continue;
                }
            }
            if pg_assignments.is_some() {
                pg_updated_keys.insert(key.0.clone());
            }
            let conflict = if existing {
                Some((
                    key.0.clone(),
                    duplicate_primary_key_error(&table, &row).to_string(),
                ))
            } else if plan.Replace {
                None
            } else {
                Self::relational_unique_conflict(&table, &working_rows, &row, flags, None)?
            };
            if let Some((_, message)) = conflict.as_ref()
                && plan.Ignore
            {
                self.set_warning_with_code(1062, duplicate_warning_message(message).to_owned());
                continue;
            }
            if let Some((conflict_key, message)) = conflict.as_ref()
                && !plan.Replace
                && plan.OnDuplicate.is_empty()
            {
                if self.defer_optimistic_insert_constraint(&table, conflict_key, message)? {
                    has_deferred_optimistic_constraint = true;
                } else {
                    return Err(SessionError::new(message.clone()));
                }
            }
            if let Some((conflict_key, _)) = conflict
                && !plan.OnDuplicate.is_empty()
            {
                touched_rows += 1;
                let mut updated = if let Some(row) = working_rows.get(&conflict_key).cloned() {
                    row
                } else {
                    self.scan_latest_with_transaction_overlay(&table)?
                        .into_iter()
                        .find_map(|(_, row)| {
                            encode_relational_row(&table, &row, flags)
                                .ok()
                                .filter(|(candidate, _)| {
                                    candidate.0.as_slice() == conflict_key.as_slice()
                                })
                                .map(|_| row)
                        })
                        .ok_or_else(|| {
                            SessionError::new("duplicate relational row was not decoded")
                        })?
                };
                let original = updated.clone();
                let mut incoming = row;
                if let Some(select_columns) = select_columns {
                    // Go resolves unqualified ON DUPLICATE expressions against
                    // both the target row and the INSERT ... SELECT source.
                    // The VALUES-shaped execution path keeps only target
                    // column names, so restore the source projection names by
                    // position before evaluating the update expression.
                    for (source_column, target_column) in
                        select_columns.iter().zip(row_columns.iter())
                    {
                        if let Some(value) = incoming.get(target_column).cloned() {
                            incoming
                                .entry(source_column.to_ascii_lowercase())
                                .or_insert(value);
                        }
                    }
                }
                for (column, expression) in &plan.OnDuplicate {
                    let value = relational_on_duplicate_value(expression, &updated, &incoming)?;
                    updated.insert(column.clone(), value);
                }
                let auto_id_column = table
                    .GetAutoIncrementColInfo()
                    .map(|column| (column, 0))
                    .or_else(|| {
                        table
                            .ContainsAutoRandomBits()
                            .then(|| table.GetPkColInfo().map(|column| (column, 1)))
                            .flatten()
                    });
                if let Some((auto_column, allocator_kind)) = auto_id_column
                    && plan
                        .OnDuplicate
                        .iter()
                        .any(|(column, _)| column == &auto_column.Name.L)
                    && original.get(&auto_column.Name.L) != updated.get(&auto_column.Name.L)
                {
                    let value = updated[&auto_column.Name.L]
                        .as_ref()
                        .ok_or_else(|| SessionError::new("ON DUPLICATE auto ID is NULL"))?
                        .parse::<u64>()
                        .map_err(|error| session_error("parse ON DUPLICATE auto ID", error))?;
                    let (_, rebased) =
                        self.allocate_runtime_auto_id(table.ID, Some(value), allocator_kind, 1, 1)?;
                    if rebased {
                        rebase_count += 1;
                    }
                }
                self.evaluate_generated_columns(&table, &mut updated)?;
                let foreign_key_check_started = std::time::Instant::now();
                let foreign_key_result = self.validate_and_lock_foreign_keys(
                    &table,
                    std::slice::from_ref(&updated),
                    &lock_rows,
                );
                foreign_key_check_time += foreign_key_check_started.elapsed();
                foreign_key_result?;
                updated_before.push(original.clone());
                updated_after.push(updated.clone());
                let (updated_key, updated_value) =
                    self.encode_relational_row_for_write(&table, &updated, flags)?;
                if updated_key.0 != conflict_key && working_rows.contains_key(&updated_key.0) {
                    return Err(duplicate_primary_key_error(&table, &updated));
                }
                let updated_insert_id = table
                    .GetAutoIncrementColInfo()
                    .or_else(|| {
                        table
                            .ContainsAutoRandomBits()
                            .then(|| table.GetPkColInfo())
                            .flatten()
                    })
                    .and_then(|column| updated.get(&column.Name.L))
                    .and_then(Option::as_ref)
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                if updated != original {
                    if let Some(mlog) = &mlog
                        && mlog.tracked_changed(&table, &original, &updated)
                    {
                        mlog.append(
                            &table,
                            &original,
                            astersql_table::mview_log::MLogDMLType::Update,
                            -1,
                            &mut mutations,
                        )?;
                        mlog.append(
                            &table,
                            &updated,
                            astersql_table::mview_log::MLogDMLType::Update,
                            1,
                            &mut mutations,
                        )?;
                    }
                    if updated_key.0 != conflict_key {
                        working_rows.remove(&conflict_key);
                        mutations.push((kv::Key(conflict_key), None));
                    }
                    mutations.extend(relational_index_mutations(
                        &table,
                        Some(&original),
                        Some(&updated),
                        flags,
                    )?);
                    working_rows.insert(updated_key.0.clone(), updated);
                    lock_rows.push(
                        working_rows
                            .get(&updated_key.0)
                            .expect("updated row was inserted")
                            .clone(),
                    );
                    mutations.push((updated_key, Some(updated_value)));
                    affected_rows += 2;
                    updated_record_rows += 1;
                    if last_insert_id == 0 {
                        last_insert_id = updated_insert_id;
                    }
                } else if client_found_rows {
                    affected_rows += 1;
                }
                continue;
            }
            // When ON DUPLICATE KEY UPDATE finds a conflict, MySQL validates
            // the updated existing row, not the discarded candidate INSERT
            // row.  Defer this check until after conflict handling so a
            // candidate with invalid foreign-key values can still produce a
            // valid updated row.
            if plan.Ignore {
                // IGNORE decides tuple-by-tuple whether to keep a row. Plain
                // multi-row INSERT/SELECT is atomic and is validated once as
                // a batch below; checking every tuple separately repeatedly
                // scans and indexes the same parent table.
                let foreign_key_check_started = std::time::Instant::now();
                let foreign_key_result = self.validate_and_lock_foreign_keys(
                    &table,
                    std::slice::from_ref(&row),
                    &lock_rows,
                );
                foreign_key_check_time += foreign_key_check_started.elapsed();
                if let Err(error) = foreign_key_result {
                    self.set_warning(error.to_string());
                    continue;
                }
            }
            let replaced_primary_row = plan
                .Replace
                .then(|| working_rows.get(&key.0).cloned())
                .flatten();
            if let (Some(mlog), Some(previous)) = (&mlog, replaced_primary_row.as_ref()) {
                mlog.append(
                    &table,
                    previous,
                    astersql_table::mview_log::MLogDMLType::Update,
                    -1,
                    &mut mutations,
                )?;
            }
            working_rows.insert(key.0.clone(), row);
            // A regular multi-row INSERT is atomic, so validating all unique
            // indexes once after the batch is sufficient.  Re-scanning every
            // existing row after each tuple makes large VALUES batches
            // quadratic.  INSERT IGNORE still needs tuple-by-tuple validation
            // because only the conflicting tuple is discarded.
            if plan.Ignore
                && let Err(error) =
                    Self::validate_unique_indexes(&table, working_rows.values(), flags)
            {
                working_rows.remove(&key.0);
                self.set_warning_with_code(
                    1062,
                    duplicate_warning_message(&error.to_string()).to_owned(),
                );
                continue;
            }
            copied_rows += 1;
            if plan.Replace {
                deleted_rows += if !replaced_unique_keys.is_empty() {
                    replaced_unique_keys.len() as u64
                } else {
                    u64::from(existing)
                };
            }
            affected_rows += if !replaced_unique_keys.is_empty() {
                replaced_unique_keys.len() as u64 + 1
            } else if existing {
                2
            } else {
                1
            };
            if last_insert_id == 0 {
                last_insert_id = candidate_insert_id.unwrap_or(0);
            }
            lock_rows.push(
                working_rows
                    .get(&key.0)
                    .expect("inserted row was inserted")
                    .clone(),
            );
            mutations.extend(relational_index_mutations(
                &table,
                replaced_primary_row.as_ref(),
                working_rows.get(&key.0),
                flags,
            )?);
            mutations.push((key, Some(value)));
            if let Some(mlog) = &mlog {
                mlog.append(
                    &table,
                    lock_rows.last().expect("inserted row was locked"),
                    if plan.Replace && (!replaced_unique_keys.is_empty() || existing) {
                        astersql_table::mview_log::MLogDMLType::Update
                    } else {
                        astersql_table::mview_log::MLogDMLType::Insert
                    },
                    1,
                    &mut mutations,
                )?;
            }
        }
        if !updated_before.is_empty() {
            self.validate_restrict_foreign_key_updates(&table, &updated_before, &updated_after)?;
            self.cascade_foreign_key_updates(&table, &updated_before, &updated_after)?;
        }
        if !has_deferred_optimistic_constraint {
            Self::validate_unique_indexes(&table, working_rows.values(), flags)?;
        }
        let foreign_key_check_started = std::time::Instant::now();
        let foreign_key_result = self.validate_and_lock_foreign_keys(&table, &lock_rows, &[]);
        foreign_key_check_time += foreign_key_check_started.elapsed();
        foreign_key_result?;
        let check_insert_time = check_insert_started.elapsed();
        let ttl_insert_rows = table
            .TTLInfo
            .as_ref()
            .filter(|info| info.Enable)
            .map_or(0, |_| lock_rows.len());
        // Project the actual inserted row images before applying mutations so
        // an output-expression error cannot commit a partial INSERT.
        let returning = if returning_output.is_some() {
            let fields = self.insert_returning_fields(statement)?;
            let alias = statement
                .Table
                .as_ref()
                .and_then(|refs| refs.TableRefs.Left.as_deref())
                .and_then(|source| match source {
                    ast::ResultSetNode::TableSource(source) if !source.AsName.L.is_empty() => {
                        Some(source.AsName.clone())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| table.Name.clone());
            // Projection reads the row maps; its scan-handle tuple slot is unused.
            let inserted_rows = lock_rows
                .iter()
                .cloned()
                .map(|row| (0, row))
                .collect::<Vec<_>>();
            let (columns, rows, _) = project_relational_rows(
                database,
                &alias,
                &table,
                &inserted_rows,
                &ast::FieldList {
                    Fields: statement.Returning.clone(),
                },
                &[],
                |args, row| self.execute_embed_text(args, row),
            )?;
            Some(ConcreteRecordSet::new_with_fields(
                columns,
                rows,
                fields.into_iter().map(Some).collect(),
            ))
        } else {
            None
        };
        self.apply_relational_mutations_with_autocommit(
            &plan.Table,
            if plan.Replace { "Replace" } else { "Insert" },
            mutations,
            unique_lock_keys_for_rows(&table, lock_rows.iter().chain(unchanged_lock_rows.iter()))
                .into_iter()
                .chain(primary_lock_keys_for_rows(
                    &table,
                    lock_rows.iter().chain(unchanged_lock_rows.iter()),
                ))
                .chain(unchanged_record_keys)
                .collect(),
            affected_rows,
            last_insert_id,
            alloc_count,
            rebase_count,
            statement_transaction.take(),
        )?;
        let insert_total_time = insert_started.elapsed();
        if let Some(report) = self.state.borrow_mut().last_dml_report.as_mut() {
            report.InsertTotalTime = insert_total_time;
            report.InsertPrepareTime = insert_total_time.saturating_sub(check_insert_time);
            report.CheckInsertTime = check_insert_time;
            report.InsertPrefetchTime = prefetch_time;
            report.ForeignKeyCheckTime = foreign_key_check_time;
            report.HasInsertRuntimeStats = true;
            report.HasForeignKeyChecks = has_foreign_key_checks;
        }
        if let Some(output) = returning_output {
            *output = returning;
        }
        self.record_ttl_insert_rows(&table, ttl_insert_rows);
        let stats_after = working_rows.into_values().collect::<Vec<_>>();
        self.record_relational_stats(&plan.Table, &table, &stats_before, &stats_after)?;
        {
            let mut state = self.state.borrow_mut();
            if records > 1 || from_select {
                let duplicates = if plan.Replace {
                    affected_rows.saturating_sub(records)
                } else if plan.Ignore {
                    records.saturating_sub(affected_rows)
                } else if client_found_rows {
                    touched_rows
                } else {
                    updated_record_rows
                };
                state.last_message = format!(
                    "Records: {records}  Duplicates: {}  Warnings: {}",
                    duplicates,
                    state.current_warnings.len()
                );
            }
        }
        Ok((copied_rows, deleted_rows))
    }

    /// Reuse the bounded UPDATE path for complete integer common handles,
    /// including tuple IN alternatives. Keep the original predicate as a
    /// residual filter; unsupported keys and partial equalities retain the scan.
    pub(super) fn integer_common_handle_point_ranges(
        &self,
        table: &astersql_meta_model::TableInfo,
        predicate: &ast::ExprNode,
    ) -> Option<Vec<RelationalRowScanRange>> {
        relational_handle_filter(table, predicate, "", self.dml_type_flags())?.point_ranges(table)
    }

    /// 执行关系型 UPDATE 计划。
    pub(super) fn execute_relational_update(
        &self,
        plan: crate::dml_runtime::UpdatePlan,
    ) -> SessionResult<()> {
        self.execute_relational_update_with_output(plan, None)
            .map(|_| ())
    }

    pub(super) fn execute_relational_update_with_output(
        &self,
        plan: crate::dml_runtime::UpdatePlan,
        returning: Option<&ast::UpdateStmt>,
    ) -> SessionResult<Option<ConcreteRecordSet>> {
        let flags = self.dml_type_flags();
        let current_database = self.current_database();
        let database = if plan.Schema.is_empty() {
            current_database.as_str()
        } else {
            plan.Schema.as_str()
        };
        let table = self
            .resolve_runtime_table(database, &plan.Table)
            .ok_or_else(|| SessionError::new(format!("unknown DML table {}", plan.Table)))?;
        if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            for (name, _) in &plan.Assignments {
                if !table.Columns.iter().any(|column| column.Name.L == *name) {
                    return Err(super::query::pg_union_error(
                        "unknown SET target column",
                        "42703",
                    ));
                }
            }
        }
        let _pg_cast_types = if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            Some(PgCastTable::enter_table(&table))
        } else {
            None
        };
        // Only the read schema includes the MVCC column. Encoding mutations
        // and maintaining indexes must use the physical table metadata.
        let mut refs = CommitTsReferences::default();
        for expr in plan
            .Predicate
            .iter()
            .chain(plan.Order.iter().map(|item| &item.Expr))
            .chain(plan.Assignments.iter().map(|(_, expr)| expr))
        {
            ast::Node::accept(expr, &mut refs);
        }
        let mut scan_table = std::borrow::Cow::Borrowed(&table);
        if !refs.is_empty() {
            refs.add_to_scan(scan_table.to_mut(), &plan.Table)?;
        }
        let mlog = RuntimeMLog::for_table(self, database, &table, flags)?;
        self.record_transaction_table_write(&table);
        let statement_timestamp = self.mysql_statement_timestamp();
        let matches_plan = |row: &HashMap<String, Option<String>>| -> SessionResult<bool> {
            if let Some(predicate) = plan.Predicate.as_ref() {
                Ok(relational_truth(
                    self.relational_query_expression_value(predicate, row, None)?
                        .as_deref(),
                ) == Some(true))
            } else {
                plan.Predicates
                    .iter()
                    .map(|(column, operator, key)| {
                        crate::dml_runtime::MatchesPredicate(row, column, operator, key)
                    })
                    .collect::<SessionResult<Vec<_>>>()
                    .map(|matches| matches.into_iter().all(|matches| matches))
            }
        };
        let select_candidates = |rows: Vec<RelationalRow>| -> SessionResult<Vec<RelationalRow>> {
            let mut candidates = rows
                .into_iter()
                .map(|row| matches_plan(&row.1).map(|matches| (row, matches)))
                .collect::<SessionResult<Vec<_>>>()?
                .into_iter()
                .filter_map(|(row, matches)| matches.then_some(row))
                .collect::<Vec<_>>();
            if !plan.Order.is_empty() {
                sort_relational_rows(&mut candidates, &plan.Order)?;
            }
            execute_relational_limit(
                candidates,
                relational_dml_limit_window(plan.Limit.as_ref())?,
            )
        };
        let primary_key_ranges = if plan.Order.is_empty() && plan.Limit.is_none() {
            plan.Predicate.as_ref().and_then(|predicate| {
                relational_primary_key_scan_ranges(&table, predicate, None)
                    .or_else(|| self.integer_common_handle_point_ranges(&table, predicate))
            })
        } else {
            None
        };
        // Keep the full-scan boundary ahead of locking and mutation.  The
        // production scan below uses a latest-read overlay for correct
        // pessimistic semantics, so mirror scan_registered_table's test hook
        // here instead of discovering the injected failure during the
        // post-commit statistics scan.
        if primary_key_ranges.is_none()
            && astersql_testkit_testfailpoint::eval_bool("session/updateFullTableScan")
        {
            return Err(SessionError::new(
                "injected failure: UPDATE reached a full relational table scan",
            ));
        }
        let lock_updates = {
            let state = self.state.borrow();
            state.transaction.is_none()
                || (!state.transaction_explicit_optimistic
                    && (!state.transaction_pessimistic
                        || state.constraint_check_in_place_pessimistic))
        };
        if lock_updates {
            let rows = if let Some(ranges) = primary_key_ranges.as_deref() {
                self.scan_latest_with_transaction_overlay_ranges(&scan_table, ranges)?
            } else {
                self.scan_latest_with_transaction_overlay(&scan_table)?
            };
            let candidates = select_candidates(rows)?;
            let domain_id = Arc::as_ptr(&self.domain) as usize;
            let mut keys = candidates
                .iter()
                .map(|(_, row)| {
                    encode_relational_row(&table, row, flags).map(|(key, _)| RuntimeRowLockKey {
                        domain_id,
                        key: key.0,
                    })
                })
                .collect::<SessionResult<Vec<_>>>()?;
            keys.extend(
                unique_lock_keys_for_rows(&table, candidates.iter().map(|(_, row)| row))
                    .into_iter()
                    .map(|key| RuntimeRowLockKey { domain_id, key }),
            );
            // A pessimistic UPDATE must also lock a unique key when no
            // committed row matches yet. Another transaction may have an
            // uncommitted INSERT for that key; block until it commits rather
            // than returning zero affected rows.
            if let Some(predicate) = plan.Predicate.as_ref() {
                keys.extend(
                    unique_lock_keys_for_predicate(&table, predicate)
                        .into_iter()
                        .map(|key| RuntimeRowLockKey { domain_id, key }),
                );
            }
            self.acquire_row_locks(keys, false, None, false)?;
        }
        let stats_before_with_handles = if lock_updates {
            if let Some(ranges) = primary_key_ranges.as_deref() {
                self.scan_latest_with_transaction_overlay_ranges(&scan_table, ranges)?
            } else {
                self.scan_latest_with_transaction_overlay(&scan_table)?
            }
        } else if let Some(ranges) = primary_key_ranges.as_deref() {
            self.scan_registered_table_ranges(&scan_table, ranges)?
        } else {
            self.scan_registered_table(&scan_table)?
        };
        let selected_keys = select_candidates(stats_before_with_handles.clone())?
            .into_iter()
            .map(|(_, row)| encode_relational_row(&table, &row, flags).map(|(key, _)| key.0))
            .collect::<SessionResult<HashSet<_>>>()?;
        let matched_rows = selected_keys.len() as u64;
        let stats_before = stats_before_with_handles
            .iter()
            .map(|(_, row)| row.clone())
            .collect::<Vec<_>>();
        let original_rows = stats_before_with_handles
            .iter()
            .map(|(_, row)| {
                encode_relational_row(&table, row, flags).map(|(key, _)| (key.0, row.clone()))
            })
            .collect::<SessionResult<HashMap<_, _>>>()?;
        let deferred_constraint_epoch = {
            let state = self.state.borrow();
            (state.transaction.is_some()
                && state.transaction_pessimistic
                && !state.constraint_check_in_place_pessimistic)
                .then_some(state.transaction_read_epoch)
        };
        if let Some(read_epoch) = deferred_constraint_epoch {
            let domain_id = Arc::as_ptr(&self.domain) as usize;
            let epochs = RUNTIME_KEY_COMMIT_EPOCHS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (_, row) in &stats_before_with_handles {
                let (key, _) = encode_relational_row(&table, row, flags)?;
                if !selected_keys.contains(&key.0) {
                    continue;
                }
                let runtime_key = RuntimeRowLockKey {
                    domain_id,
                    key: key.0,
                };
                let primary_conflict = epochs
                    .get(&runtime_key)
                    .is_some_and(|epoch| *epoch > read_epoch);
                let unique_conflict = unique_lock_keys_for_rows(&table, std::iter::once(row))
                    .into_iter()
                    .map(|key| RuntimeRowLockKey { domain_id, key })
                    .any(|key| epochs.get(&key).is_some_and(|epoch| *epoch > read_epoch));
                if primary_conflict || unique_conflict {
                    drop(epochs);
                    self.finish_transaction(false)?;
                    if unique_conflict
                        && let Some(index) = table.Indices.iter().find(|index| {
                            index.Unique && index.State == astersql_meta_model::StatePublic
                        })
                    {
                        let value = index
                            .Columns
                            .iter()
                            .filter_map(|column| row.get(&column.Name.L).cloned().flatten())
                            .collect::<Vec<_>>()
                            .join("-");
                        return Err(SessionError::new(format!(
                            "[kv:1062]Duplicate entry '{value}' for key '{}.{}'",
                            table.Name.O, index.Name.O
                        )));
                    }
                    return Err(duplicate_primary_key_error(&table, row));
                }
            }
        }
        let mut mutations = Vec::new();
        let mut affected_rows = 0;
        let mut rebase_count = 0;
        let mut updated_rows = Vec::with_capacity(stats_before.len());
        let mut lock_rows = Vec::new();
        let mut returning_rows = Vec::new();
        let bit_columns = table
            .Columns
            .iter()
            .filter(|column| column.GetType() == astersql_parser_mysql::r#type::TypeBit)
            .map(|column| column.Name.L.clone())
            .collect::<Vec<_>>();
        for (_, mut row) in stats_before_with_handles.iter().cloned() {
            let (old_key, _) = encode_relational_row(&table, &row, flags)?;
            if !selected_keys.contains(&old_key.0) {
                updated_rows.push(row);
                continue;
            }
            let original = row.clone();
            for (column, expression) in &plan.Assignments {
                if let Some(info) = table.Columns.iter().find(|info| {
                    info.Name.L == *column
                        && info.IsGenerated()
                        && crate::dml_runtime::ParseGeneratedExpr(&info.GeneratedExprString)
                            .is_ok_and(|expr| astersql_expression::IsEmbedTextFuncCall(&expr))
                }) {
                    if !matches!(
                        expression.Kind,
                        ast::ExprKind::DefaultValue | ast::ExprKind::NamedDefault(_)
                    ) {
                        return Err(SessionError::new(format!(
                            "The value specified for generated column '{}' in table '{}' is not allowed",
                            info.Name.O, table.Name.O
                        )));
                    }
                    continue;
                }
                // Keep a selected CASE literal typed so batch DXF BLOB metadata
                // follows the same conversion as a direct literal assignment.
                let Some(expression) =
                    crate::dml_runtime::CaseResult(expression, &row, None, &bit_columns)?
                else {
                    row.insert(column.clone(), None);
                    continue;
                };
                let column_info = table.Columns.iter().find(|info| info.Name.L == *column);
                let pg_integer_narrowing_assignment = self.sql_dialect()
                    == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        use astersql_parser_mysql::r#type::{TypeLong, TypeLonglong, TypeShort};
                        matches!(
                            (
                                relational_expression_type(expression, &table).GetType(),
                                column.GetType()
                            ),
                            (TypeLong | TypeLonglong, TypeShort) | (TypeLonglong, TypeLong)
                        )
                    });
                let mut value = if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.FieldType.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Int8)
                    })
                    && relational_expression_type(expression, &table).PostgreSQLArrayElement()
                        == Some(astersql_parser_types::PostgreSQLArrayElement::Int4)
                {
                    // int4 -> int8 preserves array text, shape, lower bounds and NULLs.
                    // Evaluate the source with PG semantics before staging the write,
                    // so an invalid element rejects the entire assignment.
                    self.relational_query_expression_value(expression, &row, None)?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgJson
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgJsonb
                {
                    // JSONB's source output is canonical even when the generic
                    // DML evaluator would otherwise retain the literal spelling.
                    super::pg_jsonb::cast_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgJsonb
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgJson
                {
                    // Assignment uses the same stricter numeric/Unicode domain
                    // and canonicalization as the explicit json-to-jsonb cast.
                    super::pg_jsonb::cast_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgInterval
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDuration
                {
                    pg_time_to_interval_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetFlen(),
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDuration
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgInterval
                {
                    pg_interval_to_time_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDuration
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgTimestampTz
                {
                    self.pg_timestamptz_to_time_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDuration
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDatetime
                {
                    pg_timestamp_to_time_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDatetime
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgTimestampTz
                {
                    self.pg_timestamptz_to_timestamp_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDate
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgTimestampTz
                {
                    self.pg_timestamptz_to_date_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypeDate
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDatetime
                {
                    pg_timestamp_to_date_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        column.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDatetime
                {
                    // The timestamp is a wall clock; resolve its instant using
                    // this session's timezone before storage or typmod rounding.
                    self.pg_timestamptz_relational_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column_info.unwrap().GetDecimal(),
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(
                            column.GetType(),
                            astersql_parser_mysql::r#type::TypeDatetime
                                | astersql_parser_mysql::r#type::TypePgTimestampTz
                        )
                    })
                    && relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeDate
                {
                    let column = column_info.unwrap();
                    let wall = pg_date_to_timestamp_value(
                        self.relational_query_expression_value(expression, &row, None)?,
                        column.GetDecimal(),
                    )?;
                    if column.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz {
                        self.pg_timestamptz_relational_value(wall, column.GetDecimal())?
                    } else {
                        wall
                    }
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(column.FieldType.PostgreSQLTextOid(), Some(1042 | 1043))
                            || ((column.FieldType.PostgreSQLTextOid() == Some(25)
                                || (column.GetType() == astersql_parser_mysql::r#type::TypeBlob
                                    && column.GetCharset() != "binary"))
                                && (relational_expression_type(expression, &table)
                                    .PostgreSQLTextOid()
                                    == Some(1042)
                                    || matches!(
                                        relational_expression_type(expression, &table).GetType(),
                                        astersql_parser_mysql::r#type::TypeNewDecimal
                                            | astersql_parser_mysql::r#type::TypeDouble
                                            | astersql_parser_mysql::r#type::TypeDate
                                            | astersql_parser_mysql::r#type::TypeDuration
                                            | astersql_parser_mysql::r#type::TypeDatetime
                                            | astersql_parser_mysql::r#type::TypePgTimestampTz
                                            | astersql_parser_mysql::r#type::TypePgInterval
                                            | astersql_parser_mysql::r#type::TypePgUuid
                                            | astersql_parser_mysql::r#type::TypePgJson
                                            | astersql_parser_mysql::r#type::TypePgJsonb
                                    )
                                    || relational_expression_type(expression, &table)
                                        .PostgreSQLArrayElement()
                                        == Some(
                                            astersql_parser_types::PostgreSQLArrayElement::Int4,
                                        )
                                    || relational_expression_type(expression, &table).GetFlag()
                                        & astersql_parser_mysql::r#type::IsBooleanFlag
                                        != 0
                                    || super::relational_value::pg_bytea_text_pair(
                                        &relational_expression_type(expression, &table),
                                        &column.FieldType,
                                    )))
                    })
                {
                    // Stored text columns use the shared nonbinary BLOB type.
                    // Numeric/float8 output must retain its PG formatting and special values,
                    // including UPDATE expressions unsupported by the MySQL evaluator.
                    let mut target = column_info.unwrap().FieldType.clone();
                    if target.PostgreSQLTextOid().is_none() {
                        target.SetPostgreSQLTextOid(25);
                        target.SetFlen(-1);
                    }
                    let value = self.relational_query_expression_value(expression, &row, None)?;
                    let value = if relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypePgInterval
                    {
                        self.pg_interval_output(value)?
                    } else {
                        value
                    };
                    pg_text_relational_cast(expression, &row, value, &target, false)?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && table.PostgreSQLNumericText
                    && column_info.is_some_and(|c| {
                        c.GetType() == astersql_parser_mysql::r#type::TypeNewDecimal
                    })
                {
                    pg_numeric_source_value(
                        expression,
                        self.relational_query_expression_value(expression, &row, None)?,
                        &column_info.unwrap().FieldType,
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(
                            column.GetType(),
                            astersql_parser_mysql::r#type::TypeShort
                                | astersql_parser_mysql::r#type::TypeLong
                                | astersql_parser_mysql::r#type::TypeLonglong
                        ) && !astersql_parser_mysql::r#type::HasUnsignedFlag(column.GetFlag())
                    })
                    && (relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeNewDecimal
                        || (matches!(
                            column_info.unwrap().GetType(),
                            astersql_parser_mysql::r#type::TypeShort
                                | astersql_parser_mysql::r#type::TypeLong
                                | astersql_parser_mysql::r#type::TypeLonglong
                        ) && relational_expression_type(expression, &table).GetType()
                            == astersql_parser_mysql::r#type::TypeFloat)
                        || (matches!(
                            column_info.unwrap().GetType(),
                            astersql_parser_mysql::r#type::TypeShort
                                | astersql_parser_mysql::r#type::TypeLong
                                | astersql_parser_mysql::r#type::TypeLonglong
                        ) && relational_expression_type(expression, &table).GetType()
                            == astersql_parser_mysql::r#type::TypeDouble))
                {
                    // PG numeric/float4-to-integer and float8-to-integer assignments use the explicit
                    // cast's source-specific rounding and target range check.
                    pg_integer_relational_value(
                        expression,
                        self.relational_query_expression_value(expression, &row, None)?,
                        match column_info.unwrap().GetType() {
                            astersql_parser_mysql::r#type::TypeShort => {
                                ast::CastFunctionType::PostgreSQLInt2
                            }
                            astersql_parser_mysql::r#type::TypeLong => {
                                ast::CastFunctionType::PostgreSQLInt4
                            }
                            _ => ast::CastFunctionType::PostgreSQLInt8,
                        },
                    )?
                } else if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && column_info.is_some_and(|column| {
                        matches!(
                            column.GetType(),
                            astersql_parser_mysql::r#type::TypeFloat
                                | astersql_parser_mysql::r#type::TypeDouble
                        )
                    })
                    && (relational_expression_type(expression, &table).GetType()
                        == astersql_parser_mysql::r#type::TypeNewDecimal
                        || (column_info.unwrap().GetType()
                            == astersql_parser_mysql::r#type::TypeDouble
                            && relational_expression_type(expression, &table).GetType()
                                == astersql_parser_mysql::r#type::TypeFloat)
                        || (column_info.unwrap().GetType()
                            == astersql_parser_mysql::r#type::TypeFloat
                            && relational_expression_type(expression, &table).GetType()
                                == astersql_parser_mysql::r#type::TypeDouble))
                {
                    // Apply PG numeric rounding, float8 narrowing or float4 widening before
                    // shared storage conversion can apply MySQL coercion.
                    let value = self.relational_query_expression_value(expression, &row, None)?;
                    if column_info.unwrap().GetType() == astersql_parser_mysql::r#type::TypeFloat {
                        pg_float4_relational_value(expression, value)?
                    } else {
                        pg_float8_relational_value(expression, value)?
                    }
                } else if pg_integer_narrowing_assignment {
                    // Bound integer parameters may become literals. Preserve their
                    // source value until the PG target range check below.
                    self.relational_query_expression_value(expression, &row, None)?
                } else if let Some(column_info) =
                    column_info.filter(|_| is_typed_literal(expression))
                {
                    typed_literal_to_runtime_value(expression, column_info, flags)?
                } else {
                    match expression.Kind {
                        ast::ExprKind::Function { .. }
                        | ast::ExprKind::Subquery { .. }
                        | ast::ExprKind::CompareSubquery { .. }
                        | ast::ExprKind::InSubquery { .. }
                        | ast::ExprKind::ExistsSubquery { .. } => {
                            self.relational_query_expression_value(expression, &row, None)?
                        }
                        _ => crate::dml_runtime::EvalExprWithBitColumns(
                            expression,
                            &row,
                            None,
                            &bit_columns,
                        )?,
                    }
                };
                if let (Some(column_info), Some(runtime_value)) = (column_info, value.as_deref())
                    && column_info.GetType() == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32
                {
                    let vector = astersql_types::vector::ParseVectorFloat32(runtime_value)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    vector
                        .CheckDimsFitColumn(column_info.GetFlen() as i32)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    value = Some(vector.String());
                }
                // PG integer narrowing assignments report target overflow before
                // storing a row; shared MySQL conversion must not clamp the source.
                if pg_integer_narrowing_assignment {
                    let check = if column_info.unwrap().GetType()
                        == astersql_parser_mysql::r#type::TypeShort
                    {
                        astersql_expression::pg_cast_int2(value.as_deref()).map(|_| ())
                    } else {
                        astersql_expression::pg_cast_int4(value.as_deref()).map(|_| ())
                    };
                    check.map_err(|error| {
                        SessionError::with_source(
                            error.to_string(),
                            astersql_errors::SharedError::new(error),
                        )
                    })?;
                }
                if self.sql_dialect() == ast::SqlDialect::MySQL
                    && let Some(column_info) = column_info
                    && column_info.GetType() == astersql_parser_mysql::r#type::TypeTimestamp
                    && is_typed_literal(expression)
                    && let Some(text) = value.as_deref()
                {
                    value = Some(super::mysql_timestamp::timestamp_for_storage(
                        text,
                        column_info.GetDecimal(),
                        *self.time_zone.borrow(),
                    )?);
                }
                row.insert(column.clone(), value);
            }
            let auto_id_column = table
                .GetAutoIncrementColInfo()
                .map(|column| (column, 0))
                .or_else(|| {
                    table
                        .ContainsAutoRandomBits()
                        .then(|| table.GetPkColInfo().map(|column| (column, 1)))
                        .flatten()
                });
            if let Some((auto_column, allocator_kind)) = auto_id_column
                && plan
                    .Assignments
                    .iter()
                    .any(|(column, _)| column == &auto_column.Name.L)
            {
                let value = row[&auto_column.Name.L]
                    .as_ref()
                    .ok_or_else(|| SessionError::new("updated auto ID is NULL"))?
                    .parse::<u64>()
                    .map_err(|error| session_error("parse updated auto ID", error))?;
                self.allocate_runtime_auto_id(table.ID, Some(value), allocator_kind, 1, 1)?;
                rebase_count += 1;
            }
            self.apply_mysql_on_update_timestamp(
                &table,
                &original,
                &mut row,
                plan.Assignments.iter().map(|(name, _)| name.as_str()),
                statement_timestamp,
            )?;
            self.evaluate_generated_columns(&table, &mut row)?;
            if returning.is_some() {
                returning_rows.push((0, row.clone()));
            }
            if row == original {
                updated_rows.push(row);
                continue;
            }
            let (new_key, new_value) = self.encode_relational_row_for_write(&table, &row, flags)?;
            let unique_values_changed = old_key != new_key
                || table.Indices.iter().any(|index| {
                    index.Unique
                        && index.State == astersql_meta_model::StatePublic
                        && index
                            .Columns
                            .iter()
                            .any(|column| original.get(&column.Name.L) != row.get(&column.Name.L))
                });
            if unique_values_changed {
                if primary_key_ranges.is_some() {
                    if let Some(message) =
                        self.relational_unique_kv_conflict(&table, &original, &row, flags)?
                    {
                        return Err(SessionError::new(message));
                    }
                } else if let Some((_, message)) = Self::relational_unique_conflict(
                    &table,
                    &original_rows,
                    &row,
                    flags,
                    Some(&old_key.0),
                )? {
                    return Err(SessionError::new(message));
                }
            }
            if old_key != new_key {
                if self.read_raw_kv(new_key.clone())?.is_some() {
                    return Err(duplicate_primary_key_error(&table, &row));
                }
                mutations.push((old_key, None));
            }
            let index_writes =
                relational_index_mutations(&table, Some(&original), Some(&row), flags)?;
            self.check_strict_timestamp_index_update(&table, &index_writes)?;
            mutations.extend(index_writes);
            mutations.push((new_key, Some(new_value)));
            if let Some(mlog) = &mlog
                && mlog.tracked_changed(&table, &original, &row)
            {
                mlog.append(
                    &table,
                    &original,
                    astersql_table::mview_log::MLogDMLType::Update,
                    -1,
                    &mut mutations,
                )?;
                mlog.append(
                    &table,
                    &row,
                    astersql_table::mview_log::MLogDMLType::Update,
                    1,
                    &mut mutations,
                )?;
            }
            affected_rows += 1;
            lock_rows.push(row.clone());
            updated_rows.push(row);
        }
        let output = if let Some(statement) = returning {
            let fields = self.update_returning_fields(statement)?;
            let alias = statement
                .TableRefs
                .as_ref()
                .and_then(|refs| refs.TableRefs.Left.as_deref())
                .and_then(|source| match source {
                    ast::ResultSetNode::TableSource(source) if !source.AsName.L.is_empty() => {
                        Some(source.AsName.clone())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| table.Name.clone());
            let (columns, rows, _) = project_relational_rows(
                database,
                &alias,
                &table,
                &returning_rows,
                &ast::FieldList {
                    Fields: statement.Returning.clone(),
                },
                &[],
                |args, row| self.execute_embed_text(args, row),
            )?;
            Some(ConcreteRecordSet::new_with_fields(
                columns,
                rows,
                fields.into_iter().map(Some).collect(),
            ))
        } else {
            None
        };
        Self::validate_unique_indexes(&table, updated_rows.iter(), flags)?;
        self.validate_and_lock_foreign_keys(&table, &updated_rows, &[])?;
        self.validate_restrict_foreign_key_updates(&table, &stats_before, &updated_rows)?;
        self.cascade_foreign_key_updates(&table, &stats_before, &updated_rows)?;
        let reported_affected_rows = if self.sql_dialect() == ast::SqlDialect::PostgreSQL
            || self.state.borrow().client_capability
                & astersql_parser_mysql::r#const::ClientFoundRows
                != 0
        {
            matched_rows
        } else {
            affected_rows
        };
        self.apply_relational_mutations(
            &plan.Table,
            "Update",
            mutations,
            unique_lock_keys_for_rows(&table, lock_rows.iter()),
            reported_affected_rows,
            0,
            0,
            rebase_count,
        )?;
        let warning_count = self.state.borrow().current_warnings.len();
        self.state.borrow_mut().last_message = format!(
            "Rows matched: {matched_rows}  Changed: {affected_rows}  Warnings: {warning_count}"
        );
        let stats_after = if primary_key_ranges.is_some() {
            updated_rows
        } else {
            self.scan_registered_table(&table)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>()
        };
        self.record_relational_stats(&plan.Table, &table, &stats_before, &stats_after)?;
        Ok(output)
    }

    pub(super) fn relational_join_target_row(
        table: &astersql_meta_model::TableInfo,
        qualifier: &str,
        joined: &HashMap<String, Option<String>>,
    ) -> HashMap<String, Option<String>> {
        let mut row = table
            .Columns
            .iter()
            .map(|column| {
                let qualified = format!("{qualifier}.{}", column.Name.L);
                (
                    column.Name.L.clone(),
                    joined
                        .get(&qualified)
                        .or_else(|| joined.get(&column.Name.L))
                        .cloned()
                        .unwrap_or(None),
                )
            })
            .collect::<HashMap<_, _>>();
        if !table.PKIsHandle && !table.IsCommonHandle && table.GetAutoIncrementColInfo().is_none() {
            let qualified = format!("{qualifier}._tidb_rowid");
            row.insert(
                "_tidb_rowid".to_owned(),
                joined
                    .get(&qualified)
                    .or_else(|| joined.get("_tidb_rowid"))
                    .cloned()
                    .unwrap_or(None),
            );
        }
        row
    }

    pub(super) fn execute_relational_join_update(
        &self,
        statement: &ast::UpdateStmt,
    ) -> SessionResult<()> {
        let table_refs = statement
            .TableRefs
            .as_ref()
            .ok_or_else(|| SessionError::new("UPDATE has no table references"))?;
        let mut sources = Vec::new();
        if let Some(left) = table_refs.TableRefs.Left.as_deref() {
            collect_physical_table_sources(left, &mut sources);
        }
        if let Some(right) = table_refs.TableRefs.Right.as_deref() {
            collect_physical_table_sources(right, &mut sources);
        }
        let target_source = sources
            .first()
            .copied()
            .ok_or_else(|| SessionError::new("UPDATE join has no target table"))?;
        // All RHS values must refer to the same pre-update record versions.
        // Collect mutations for both sides before committing either target.
        let joined = {
            let _scope = self.source_commit_ts_scope(statement);
            self.execute_insert_select_join(&table_refs.TableRefs)?
        };
        let mut mutations = Vec::new();
        let mut lock_keys = Vec::new();
        let mut stats = Vec::new();
        let mut affected_rows = 0_u64;
        let mut matched_rows = 0_u64;
        for (position, source) in sources.iter().copied().enumerate() {
            let alias = if source.AsName.L.is_empty() {
                &source.Source.Name.L
            } else {
                &source.AsName.L
            };
            let assignments = statement
                .List
                .iter()
                .filter(|assignment| {
                    let name = &assignment.Column.Table.L;
                    if name.is_empty() {
                        position == 0
                    } else {
                        name == alias
                    }
                })
                .collect::<Vec<_>>();
            if assignments.is_empty() {
                continue;
            }
            let database = if source.Source.Schema.L.is_empty() {
                self.current_database()
            } else {
                source.Source.Schema.L.clone()
            };
            let (_, table) = self
                .mdl_stats_table(&database, &source.Source.Name.L)
                .ok_or_else(|| {
                    SessionError::new(format!("unknown DML table {}", source.Source.Name.O))
                })?;
            let flags = self.dml_type_flags();
            let mlog = RuntimeMLog::for_table(self, &database, &table, flags)?;
            let stats_before = self
                .scan_registered_table(&table)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>();
            let mut updated_rows = stats_before.clone();
            let mut updated_keys = HashSet::new();
            for joined_row in &joined.rows {
                if let Some(predicate) = statement.Where.as_ref()
                    && !self.insert_select_predicate(predicate, joined_row)?
                {
                    continue;
                }
                let original = Self::relational_join_target_row(&table, alias, joined_row);
                let (old_key, _) = encode_relational_row(&table, &original, flags)?;
                if !updated_keys.insert(old_key.0.clone()) {
                    continue;
                }
                let mut updated = original.clone();
                for assignment in &assignments {
                    let value =
                        self.relational_query_expression_value(&assignment.Expr, joined_row, None)?;
                    updated.insert(assignment.Column.Name.L.clone(), value);
                }
                self.evaluate_generated_columns(&table, &mut updated)?;
                if updated == original {
                    continue;
                }
                let (new_key, new_value) =
                    self.encode_relational_row_for_write(&table, &updated, flags)?;
                if new_key != old_key {
                    mutations.push((old_key, None));
                }
                mutations.extend(relational_index_mutations(
                    &table,
                    Some(&original),
                    Some(&updated),
                    flags,
                )?);
                mutations.push((new_key, Some(new_value)));
                if let Some(mlog) = &mlog
                    && mlog.tracked_changed(&table, &original, &updated)
                {
                    mlog.append(
                        &table,
                        &original,
                        astersql_table::mview_log::MLogDMLType::Update,
                        -1,
                        &mut mutations,
                    )?;
                    mlog.append(
                        &table,
                        &updated,
                        astersql_table::mview_log::MLogDMLType::Update,
                        1,
                        &mut mutations,
                    )?;
                }
                if let Some(row) = updated_rows.iter_mut().find(|row| **row == original) {
                    *row = updated;
                }
                affected_rows += 1;
            }
            Self::validate_unique_indexes(&table, updated_rows.iter(), flags)?;
            matched_rows += updated_keys.len() as u64;
            lock_keys.extend(unique_lock_keys_for_rows(&table, updated_rows.iter()));
            stats.push((table, stats_before));
        }
        let reported_affected_rows = if self.state.borrow().client_capability
            & astersql_parser_mysql::r#const::ClientFoundRows
            != 0
        {
            matched_rows
        } else {
            affected_rows
        };
        self.apply_relational_mutations(
            &target_source.Source.Name.L,
            "Update",
            mutations,
            lock_keys,
            reported_affected_rows,
            0,
            0,
            0,
        )?;
        let warning_count = self.state.borrow().current_warnings.len();
        self.state.borrow_mut().last_message = format!(
            "Rows matched: {matched_rows}  Changed: {affected_rows}  Warnings: {warning_count}"
        );
        for (table, stats_before) in stats {
            let stats_after = self
                .scan_registered_table(&table)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>();
            self.record_relational_stats(&table.Name.L, &table, &stats_before, &stats_after)?;
        }
        Ok(())
    }

    /// 执行关系型 DELETE 计划。
    pub(super) fn execute_relational_delete(
        &self,
        plan: crate::dml_runtime::DeletePlan,
    ) -> SessionResult<()> {
        self.execute_relational_delete_with_output(plan, None)
            .map(|_| ())
    }

    pub(super) fn execute_relational_delete_with_output(
        &self,
        plan: crate::dml_runtime::DeletePlan,
        returning: Option<&ast::DeleteStmt>,
    ) -> SessionResult<Option<ConcreteRecordSet>> {
        let flags = self.dml_type_flags();
        let current_database = self.current_database();
        let database = if plan.Schema.is_empty() {
            current_database.as_str()
        } else {
            plan.Schema.as_str()
        };
        let table = self
            .resolve_runtime_table(database, &plan.Table)
            .ok_or_else(|| SessionError::new(format!("unknown DML table {}", plan.Table)))?;
        let _pg_cast_types = if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            Some(PgCastTable::enter_table(&table))
        } else {
            None
        };
        // Only the read schema includes the MVCC column. Encoding mutations
        // and maintaining indexes must use the physical table metadata.
        let mut refs = CommitTsReferences::default();
        for expr in plan
            .Predicate
            .iter()
            .chain(plan.Order.iter().map(|item| &item.Expr))
        {
            ast::Node::accept(expr, &mut refs);
        }
        let mut scan_table = std::borrow::Cow::Borrowed(&table);
        if !refs.is_empty() {
            refs.add_to_scan(scan_table.to_mut(), &plan.Table)?;
        }
        let mlog = RuntimeMLog::for_table(self, database, &table, flags)?;
        self.record_transaction_table_write(&table);
        let matches_plan = |row: &HashMap<String, Option<String>>| -> SessionResult<bool> {
            if let Some(predicate) = plan.Predicate.as_ref() {
                let value = match predicate.Kind {
                    ast::ExprKind::Subquery { .. }
                    | ast::ExprKind::CompareSubquery { .. }
                    | ast::ExprKind::InSubquery { .. }
                    | ast::ExprKind::ExistsSubquery { .. } => {
                        self.relational_query_expression_value(predicate, row, None)?
                    }
                    _ => relational_table_expression_value(predicate, row, &table)?,
                };
                Ok(relational_truth(value.as_deref()) == Some(true))
            } else {
                plan.Predicates
                    .iter()
                    .map(|(column, operator, key)| {
                        crate::dml_runtime::MatchesPredicate(row, column, operator, key)
                    })
                    .collect::<SessionResult<Vec<_>>>()
                    .map(|matches| matches.into_iter().all(|matches| matches))
            }
        };
        let mut stats_before_with_handles = match self.pg_move_source_rows(table.ID, "delete") {
            Some(rows) => rows,
            None => self.scan_registered_table(&scan_table)?,
        };
        let mut candidates = stats_before_with_handles
            .iter()
            .map(|row| matches_plan(&row.1).map(|matches| (row.clone(), matches)))
            .collect::<SessionResult<Vec<_>>>()?
            .into_iter()
            .filter_map(|(row, matches)| matches.then_some(row))
            .collect::<Vec<_>>();
        if !plan.Order.is_empty() {
            sort_relational_rows(&mut candidates, &plan.Order)?;
        }
        let selected_keys = execute_relational_limit(
            candidates,
            relational_dml_limit_window(plan.Limit.as_ref())?,
        )?
        .into_iter()
        .map(|(_, row)| encode_relational_row(&table, &row, flags).map(|(key, _)| key.0))
        .collect::<SessionResult<HashSet<_>>>()?;
        let lock_deletes = {
            let state = self.state.borrow();
            state.transaction.is_none() || state.transaction_pessimistic
        };
        if lock_deletes {
            let domain_id = Arc::as_ptr(&self.domain) as usize;
            self.acquire_row_locks(
                selected_keys
                    .iter()
                    .cloned()
                    .map(|key| RuntimeRowLockKey { domain_id, key })
                    .collect(),
                false,
                None,
                false,
            )?;
            // A concurrent UPDATE may commit while DELETE waits for the record.
            // Build deletions from the current row, including its new index keys.
            stats_before_with_handles = self.scan_latest_with_transaction_overlay(&scan_table)?;
        }
        let stats_before = stats_before_with_handles
            .iter()
            .map(|(_, row)| row.clone())
            .collect::<Vec<_>>();
        let mut mutations = Vec::new();
        let mut deleted_rows = Vec::new();
        let mut affected_rows = 0;
        for (_, row) in stats_before_with_handles {
            let (key, _) = encode_relational_row(&table, &row, flags)?;
            if selected_keys.contains(&key.0) && matches_plan(&row)? {
                mutations.push((key, None));
                mutations.extend(relational_index_mutations(&table, Some(&row), None, flags)?);
                if let Some(mlog) = &mlog {
                    mlog.append(
                        &table,
                        &row,
                        astersql_table::mview_log::MLogDMLType::Delete,
                        -1,
                        &mut mutations,
                    )?;
                }
                deleted_rows.push(row);
                affected_rows += 1;
            }
        }
        // Evaluate from the rows selected for this deletion before any mutation,
        // including cascading writes. A projection failure must not delete rows.
        let output = if let Some(statement) = returning {
            let fields = self.delete_returning_fields(statement)?;
            let alias = statement
                .TableRefs
                .as_ref()
                .and_then(|refs| refs.TableRefs.Left.as_deref())
                .and_then(|source| match source {
                    ast::ResultSetNode::TableSource(source) if !source.AsName.L.is_empty() => {
                        Some(source.AsName.clone())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| table.Name.clone());
            let row_images = deleted_rows
                .iter()
                .cloned()
                .map(|row| (0, row))
                .collect::<Vec<_>>();
            let (columns, rows, _) = project_relational_rows(
                database,
                &alias,
                &table,
                &row_images,
                &ast::FieldList {
                    Fields: statement.Returning.clone(),
                },
                &[],
                |args, row| self.execute_embed_text(args, row),
            )?;
            Some(ConcreteRecordSet::new_with_fields(
                columns,
                rows,
                fields.into_iter().map(Some).collect(),
            ))
        } else {
            None
        };
        self.cascade_foreign_key_deletes(&table, &deleted_rows)?;
        self.apply_relational_mutations(
            &plan.Table,
            "Delete",
            mutations,
            unique_lock_keys_for_rows(&table, deleted_rows.iter()),
            affected_rows,
            0,
            0,
            0,
        )?;
        let stats_after = self
            .scan_registered_table(&table)?
            .into_iter()
            .map(|(_, row)| row)
            .collect::<Vec<_>>();
        self.record_relational_stats(&plan.Table, &table, &stats_before, &stats_after)?;
        Ok(output)
    }

    pub(super) fn execute_relational_join_delete(
        &self,
        statement: &ast::DeleteStmt,
    ) -> SessionResult<()> {
        let table_refs = statement
            .TableRefs
            .as_ref()
            .ok_or_else(|| SessionError::new("DELETE has no table references"))?;
        let mut sources = Vec::new();
        if let Some(left) = table_refs.TableRefs.Left.as_deref() {
            collect_physical_table_sources(left, &mut sources);
        }
        if let Some(right) = table_refs.TableRefs.Right.as_deref() {
            collect_physical_table_sources(right, &mut sources);
        }
        let target_sources = if statement.Tables.is_empty() {
            sources.first().copied().into_iter().collect::<Vec<_>>()
        } else {
            statement
                .Tables
                .iter()
                .map(|requested| {
                    sources
                        .iter()
                        .copied()
                        .find(|source| {
                            requested.Name.L == source.Source.Name.L
                                || requested.Name.L == source.AsName.L
                                || requested.Name.L.is_empty()
                        })
                        .ok_or_else(|| {
                            SessionError::new(format!(
                                "DELETE join target {} is not in table references",
                                requested.Name.O
                            ))
                        })
                })
                .collect::<SessionResult<Vec<_>>>()?
        };
        if target_sources.is_empty() {
            return Err(SessionError::new("DELETE join has no target table"));
        }
        if self.sql_dialect() == ast::SqlDialect::MySQL {
            for target in &target_sources {
                self.check_delete_target_privilege(target)?;
            }
        }
        let flags = self.dml_type_flags();
        let joined = self.execute_insert_select_join(&table_refs.TableRefs)?;
        let mut joined_rows = Vec::new();
        for joined_row in joined.rows {
            if let Some(predicate) = statement.Where.as_ref()
                && !self.insert_select_predicate(predicate, &joined_row)?
            {
                continue;
            }
            joined_rows.push(joined_row);
        }
        for target_source in target_sources {
            let database = if target_source.Source.Schema.L.is_empty() {
                self.current_database()
            } else {
                target_source.Source.Schema.L.clone()
            };
            let (_, table) = self
                .mdl_stats_table(&database, &target_source.Source.Name.L)
                .ok_or_else(|| {
                    SessionError::new(format!("unknown DML table {}", target_source.Source.Name.O))
                })?;
            let mlog = RuntimeMLog::for_table(self, &database, &table, flags)?;
            let qualifier = if target_source.AsName.L.is_empty() {
                target_source.Source.Name.L.as_str()
            } else {
                target_source.AsName.L.as_str()
            };
            let stats_before = self
                .scan_registered_table(&table)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>();
            let mut mutations = Vec::new();
            let mut deleted_rows = Vec::new();
            let mut deleted_keys = HashSet::new();
            for joined_row in &joined_rows {
                let row = Self::relational_join_target_row(&table, qualifier, joined_row);
                let (key, _) = encode_relational_row(&table, &row, flags)?;
                if !deleted_keys.insert(key.0.clone()) {
                    continue;
                }
                mutations.push((key, None));
                mutations.extend(relational_index_mutations(&table, Some(&row), None, flags)?);
                if let Some(mlog) = &mlog {
                    mlog.append(
                        &table,
                        &row,
                        astersql_table::mview_log::MLogDMLType::Delete,
                        -1,
                        &mut mutations,
                    )?;
                }
                deleted_rows.push(row);
            }
            self.cascade_foreign_key_deletes(&table, &deleted_rows)?;
            self.apply_relational_mutations(
                &target_source.Source.Name.L,
                "Delete",
                mutations,
                unique_lock_keys_for_rows(&table, deleted_rows.iter()),
                deleted_rows.len() as u64,
                0,
                0,
                0,
            )?;
            let stats_after = self
                .scan_registered_table(&table)?
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>();
            self.record_relational_stats(
                &target_source.Source.Name.L,
                &table,
                &stats_before,
                &stats_after,
            )?;
        }
        Ok(())
    }
}

/// Bind the two INSERT conflict row identities without losing their qualifiers.
fn pg_conflict_bind_expression(
    expression: &ast::ExprNode,
    table: &astersql_meta_model::TableInfo,
    alias: &str,
) -> SessionResult<ast::ExprNode> {
    let mut bound = expression.clone();
    match &mut bound.Kind {
        ast::ExprKind::Column(column) => {
            if column.Table.L == "excluded" && alias == "excluded" {
                return Err(super::query::pg_union_error(
                    "ambiguous excluded reference",
                    "42702",
                ));
            }
            if !column.Schema.L.is_empty()
                || (!column.Table.L.is_empty()
                    && column.Table.L != alias
                    && column.Table.L != "excluded")
            {
                return Err(super::query::pg_union_error(
                    "invalid conflict row reference",
                    "42P01",
                ));
            }
            if !table
                .Columns
                .iter()
                .any(|field| field.Name.L == column.Name.L)
            {
                return Err(super::query::pg_union_error(
                    "unknown conflict column",
                    "42703",
                ));
            }
            if !column.Table.L.is_empty() {
                column.Name.L = format!("{}.{}", column.Table.L, column.Name.L);
            }
        }
        ast::ExprKind::Value(_) => {}
        ast::ExprKind::Parentheses(inner) => {
            **inner = pg_conflict_bind_expression(inner, table, alias)?
        }
        ast::ExprKind::Cast { Expr, Tp, .. }
            if matches!(Tp.PostgreSQLTypeOid(), Some(21 | 23 | 20)) =>
        {
            **Expr = pg_conflict_bind_expression(Expr, table, alias)?;
        }
        ast::ExprKind::Unary { Op, V } if matches!(Op.as_str(), "+" | "-") => {
            **V = pg_conflict_bind_expression(V, table, alias)?;
        }
        ast::ExprKind::Binary { Op, L, R } if matches!(Op.as_str(), "+" | "-" | "*" | "/") => {
            **L = pg_conflict_bind_expression(L, table, alias)?;
            **R = pg_conflict_bind_expression(R, table, alias)?;
        }
        _ => {
            return Err(super::query::pg_union_error(
                "unsupported conflict update expression",
                "0A000",
            ));
        }
    }
    Ok(bound)
}

/// Keep the action predicate separate from partial-index target inference.
fn pg_conflict_bind_predicate(
    expression: &ast::ExprNode,
    table: &astersql_meta_model::TableInfo,
    alias: &str,
) -> SessionResult<ast::ExprNode> {
    let mut bound = expression.clone();
    match &mut bound.Kind {
        ast::ExprKind::Binary { Op, L, R } if Op == "<" => {
            **L = pg_conflict_bind_expression(L, table, alias)?;
            **R = pg_conflict_bind_expression(R, table, alias)?;
        }
        ast::ExprKind::Cast { Expr, Tp, .. }
            if Tp.PostgreSQLTypeOid() == Some(16)
                && matches!(&Expr.Kind, ast::ExprKind::Value(_)) => {}
        ast::ExprKind::Value(value)
            if matches!(
                value.Datum,
                ast::ValueDatum::Null | ast::ValueDatum::Bool(_)
            ) => {}
        ast::ExprKind::Parentheses(inner) => {
            **inner = pg_conflict_bind_predicate(inner, table, alias)?;
        }
        _ => {
            return Err(super::query::pg_union_error(
                "unsupported conflict action predicate",
                "0A000",
            ));
        }
    }
    Ok(bound)
}

pub(super) fn pg_conflict_check_constraints(
    table: &astersql_meta_model::TableInfo,
    row: &HashMap<String, Option<String>>,
) -> SessionResult<()> {
    for constraint in table.Constraints.iter().filter(|constraint| {
        constraint.Enforced && constraint.State == astersql_meta_model::StatePublic
    }) {
        let rendered = table
            .PostgreSQLChecks
            .get(&constraint.ID)
            .map(|bound| {
                bound
                    .render(table, true, &mut Vec::new())
                    .ok_or_else(|| SessionError::new("invalid bound CHECK dependency"))
            })
            .transpose()?;
        let expression = crate::dml_runtime::ParseGeneratedExpr(
            rendered.as_deref().unwrap_or(&constraint.ExprString),
        )?;
        match crate::dml_runtime::EvalExpr(&expression, row, None)?.as_deref() {
            None | Some("1") => {}
            Some("0") => {
                return Err(super::query::pg_union_error(
                    &format!("Check constraint '{}' is violated.", constraint.Name.O),
                    "23514",
                ));
            }
            Some(_) => {
                return Err(SessionError::new(
                    "PostgreSQL CHECK expression did not evaluate to a boolean",
                ));
            }
        }
    }
    Ok(())
}

/// Resolved target column metadata for a PostgreSQL COPY IN session handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgCopyInColumn {
    pub name: String,
    pub pg_oid: u32,
    pub not_null: bool,
}

/// Prepared relation metadata returned when opening a PostgreSQL COPY IN handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgCopyInTarget {
    pub database: String,
    pub physical_table: String,
    pub columns: Vec<PgCopyInColumn>,
}

/// Active PostgreSQL COPY IN write handle stored inside the owning session.
/// Accumulates validated typed rows (never SQL strings) and applies them
/// atomically through `execute_relational_insert_with_load_counts` on finish.
pub(super) struct PgCopyInHandle {
    database: String,
    physical_table: String,
    display_table: String,
    columns: Vec<(astersql_meta_model::ColumnInfo, u32)>,
    staged_rows: Vec<Vec<ast::ExprNode>>,
}

fn pg_copy_in_cast_expr(
    text: String,
    field_type: u8,
    function_type: ast::CastFunctionType,
) -> ast::ExprNode {
    ast::ExprNode {
        Kind: ast::ExprKind::Cast {
            Expr: Box::new(ast::NewValueExpr(text, "utf8mb4", "utf8mb4_bin")),
            Tp: astersql_parser_types::NewFieldType(field_type),
            FunctionType: function_type,
            ExplicitCharSet: false,
        },
        ..Default::default()
    }
}

fn pg_copy_in_column_oid(column: &astersql_meta_model::ColumnInfo) -> SessionResult<u32> {
    use astersql_parser_mysql::r#type::*;
    if column.FieldType.PostgreSQLArrayElement().is_some()
        || column.FieldType.PostgreSQLRecordFields().is_some()
    {
        return Err(super::pg_schema::namespace_error(
            "0A000",
            &format!(
                "COPY FROM STDIN is not supported for column \"{}\" of this type",
                column.Name.O
            ),
        ));
    }
    if let Some(oid) = column.FieldType.PostgreSQLTextOid()
        && matches!(oid, 25 | 1042 | 1043)
    {
        return Ok(oid);
    }
    let flags = column.GetFlag();
    if flags & IsBooleanFlag != 0 {
        return Ok(16);
    }
    let unsigned = HasUnsignedFlag(flags);
    match column.GetType() {
        TypeShort if !unsigned => Ok(21),
        TypeLong if !unsigned => Ok(23),
        TypeLonglong if !unsigned => Ok(20),
        TypeFloat => Ok(700),
        TypeDouble => Ok(701),
        TypeNewDecimal => Ok(1700),
        TypeDate | TypeNewDate => Ok(1082),
        TypeDuration => Ok(1083),
        TypeDatetime | TypeTimestamp => Ok(1114),
        TypePgTimestampTz => Ok(1184),
        TypePgInterval => Ok(1186),
        TypePgJson => Ok(114),
        TypePgJsonb => Ok(3802),
        // Note: TypePgUuid (OID 2950) does not yet have row storage/scan support
        // in row_codec.rs / relational_scan.rs, so reject it pre-G with 0A000
        // rather than accepting G and failing in Datum::ConvertTo.
        TypeVarchar | TypeVarString | TypeString | TypeBlob | TypeTinyBlob | TypeMediumBlob
        | TypeLongBlob => {
            if column.GetCharset() == "binary" {
                Ok(17)
            } else {
                Ok(25)
            }
        }
        _ => Err(super::pg_schema::namespace_error(
            "0A000",
            &format!(
                "COPY FROM STDIN is not supported for column \"{}\" of this type",
                column.Name.O
            ),
        )),
    }
}

fn pg_copy_system_relation_rejection(table: &str) -> Option<(&'static str, String)> {
    if matches!(
        table,
        "pg_indexes"
            | "pg_settings"
            | "pg_roles"
            | "pg_user"
            | "pg_shadow"
            | "pg_views"
            | "pg_tables"
            | "pg_matviews"
            | "pg_sequences"
            | "pg_locks"
            | "pg_stat_activity"
    ) {
        return Some(("42809", format!("cannot copy to view \"{table}\"")));
    }
    if super::pg_table::PG_SYSTEM_RELATIONS
        .iter()
        .any(|(name, _)| *name == table)
    {
        return Some((
            "42501",
            format!("permission denied: \"{table}\" is a system catalog"),
        ));
    }
    None
}

fn pg_copy_is_information_schema_view(table: &str) -> bool {
    matches!(
        table,
        "schemata"
            | "tables"
            | "views"
            | "columns"
            | "table_constraints"
            | "key_column_usage"
            | "referential_constraints"
            | "constraint_column_usage"
    )
}

impl ConcreteSession {
    fn pg_has_index_named(
        &self,
        database: &str,
        schema: Option<&str>,
        name: &str,
    ) -> SessionResult<bool> {
        let facts = self.pg_namespace_facts()?;
        let schemas: Vec<String> = if let Some(schema) = schema {
            let Some(fact) = facts.iter().find(|f| f.name == schema && f.usage) else {
                return Ok(false);
            };
            vec![fact.name.clone()]
        } else {
            let actor = self.pg_schema_identity();
            self.state
                .borrow()
                .pg_search_path
                .iter()
                .filter_map(|entry| {
                    let candidate = if entry == "$user" { &actor } else { entry };
                    facts
                        .iter()
                        .find(|fact| fact.name == *candidate && fact.usage)
                        .map(|fact| fact.name.clone())
                })
                .collect()
        };
        let snapshot = self.domain.info_schema();
        let Ok(tables) = snapshot.SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        else {
            return Ok(false);
        };
        for schema_name in schemas {
            if schema_name == "pg_catalog" {
                continue;
            }
            let Some(fact) = facts.iter().find(|f| f.name == schema_name) else {
                continue;
            };
            let target_ns = if schema_name == "public" {
                None
            } else {
                Some(fact.id)
            };
            for tbl in &tables {
                let Some(model) = tbl.model_meta.as_ref() else {
                    continue;
                };
                if model.State != astersql_meta_model::StatePublic {
                    continue;
                }
                let model_ns = model.PostgreSQLNamespace.as_ref().map(|(id, _)| *id);
                if model_ns != target_ns {
                    continue;
                }
                if model.Indices.iter().any(|idx| {
                    idx.State == astersql_meta_model::StatePublic && idx.Name.O == name
                }) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Open a PostgreSQL COPY IN handle on this session after resolving the
    /// relation, verifying object kind/columns/privileges/types before `G`.
    pub fn pg_copy_in_begin(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
        table: &str,
        columns: Option<&[(String, bool)]>,
    ) -> SessionResult<PgCopyInTarget> {
        *self.pg_copy_in.borrow_mut() = None;
        self.begin_pg_date_statement();

        let current_db = self.current_database();
        if current_db.is_empty() {
            return Err(super::pg_schema::namespace_error(
                "3D000",
                "no current database selected",
            ));
        }
        if let Some(requested_db) = database
            && requested_db != current_db
        {
            return Err(super::pg_schema::namespace_error(
                "0A000",
                "cross-database references are not implemented",
            ));
        }

        if schema == Some("pg_catalog") {
            let facts = self.pg_namespace_facts()?;
            let fact = facts
                .iter()
                .find(|f| f.name == "pg_catalog")
                .ok_or_else(|| {
                    super::pg_schema::namespace_error("42P01", "relation does not exist")
                })?;
            if !fact.usage {
                return Err(super::pg_schema::namespace_error(
                    "42501",
                    "permission denied for schema",
                ));
            }
            if let Some((state, message)) = pg_copy_system_relation_rejection(table) {
                return Err(super::pg_schema::namespace_error(state, &message));
            }
            return Err(super::pg_schema::namespace_error(
                "42P01",
                "relation does not exist",
            ));
        }

        if schema == Some("information_schema") {
            let facts = self.pg_namespace_facts()?;
            let fact = facts
                .iter()
                .find(|f| f.name == "information_schema")
                .ok_or_else(|| {
                    super::pg_schema::namespace_error("42P01", "relation does not exist")
                })?;
            if !fact.usage {
                return Err(super::pg_schema::namespace_error(
                    "42501",
                    "permission denied for schema",
                ));
            }
            if pg_copy_is_information_schema_view(table) {
                return Err(super::pg_schema::namespace_error(
                    "42809",
                    &format!("cannot copy to view \"{table}\""),
                ));
            }
        }

        let physical = match self.pg_bind_relation(schema, table, false) {
            Ok(physical) => physical,
            Err(error) => {
                if error
                    .pg_function_error()
                    .is_some_and(|e| e.state == "42P01")
                {
                    if self.pg_has_index_named(&current_db, schema, table)? {
                        return Err(super::pg_schema::namespace_error(
                            "42809",
                            &format!("cannot copy to non-table relation \"{table}\""),
                        ));
                    }
                    if schema.is_none()
                        && let Some((state, message)) = pg_copy_system_relation_rejection(table)
                    {
                        return Err(super::pg_schema::namespace_error(state, &message));
                    }
                }
                return Err(error);
            }
        };

        let table_info = self
            .resolve_runtime_table(&current_db, &physical)
            .ok_or_else(|| super::pg_schema::namespace_error("42P01", "relation does not exist"))?;
        if table_info.IsView() || table_info.PostgreSQLView.is_some() {
            return Err(super::pg_schema::namespace_error(
                "42809",
                &format!("cannot copy to view \"{table}\""),
            ));
        }
        if table_info.Sequence.is_some() {
            return Err(super::pg_schema::namespace_error(
                "42809",
                &format!("cannot copy to sequence \"{table}\""),
            ));
        }
        if table_info.Partition.is_some() {
            return Err(super::pg_schema::namespace_error(
                "0A000",
                &format!("COPY FROM STDIN is not supported for partitioned table \"{table}\""),
            ));
        }

        let mut selected_columns = Vec::new();
        if let Some(requested) = columns {
            let mut seen = HashSet::new();
            for (col_name, _quoted) in requested {
                let col_info = table_info
                    .Columns
                    .iter()
                    .find(|c| {
                        c.State == astersql_meta_model::StatePublic
                            && !c.Hidden
                            && c.Name.O == *col_name
                    })
                    .ok_or_else(|| {
                        super::pg_schema::namespace_error(
                            "42703",
                            &format!(
                                "column \"{col_name}\" of relation \"{table}\" does not exist"
                            ),
                        )
                    })?;
                if col_info.IsGenerated() {
                    return Err(super::pg_schema::namespace_error(
                        "0A000",
                        &format!("cannot copy to generated column \"{}\"", col_info.Name.O),
                    ));
                }
                if !seen.insert(col_info.ID) {
                    return Err(super::pg_schema::namespace_error(
                        "42701",
                        &format!("column \"{}\" specified more than once", col_info.Name.O),
                    ));
                }
                selected_columns.push(col_info.clone());
            }
        } else {
            for col_info in table_info.Columns.iter().filter(|c| {
                c.State == astersql_meta_model::StatePublic && !c.Hidden && !c.IsGenerated()
            }) {
                selected_columns.push(col_info.clone());
            }
        }

        // Enforce real PG table/column INSERT privileges before checking column
        // capability gates and before emitting G.
        if self.pg_table_model_access(&table_info, 1)? == Some(false) {
            let col_names = selected_columns
                .iter()
                .map(|col| col.Name.O.clone())
                .collect::<Vec<_>>();
            if col_names.is_empty() || !self.pg_column_model_access(&table_info, &col_names, 1)? {
                return Err(super::pg_schema::namespace_error(
                    "42501",
                    &format!("permission denied for table {table}"),
                ));
            }
        }

        let mut resolved = Vec::with_capacity(selected_columns.len());
        for col_info in selected_columns {
            let oid = pg_copy_in_column_oid(&col_info)?;
            resolved.push((col_info, oid));
        }

        let target_columns = resolved
            .iter()
            .map(|(col, oid)| PgCopyInColumn {
                name: col.Name.O.clone(),
                pg_oid: *oid,
                not_null: astersql_parser_mysql::r#type::HasNotNullFlag(col.GetFlag()),
            })
            .collect();

        *self.pg_copy_in.borrow_mut() = Some(PgCopyInHandle {
            database: current_db.clone(),
            physical_table: physical.clone(),
            display_table: table.to_owned(),
            columns: resolved,
            staged_rows: Vec::new(),
        });

        Ok(PgCopyInTarget {
            database: current_db,
            physical_table: physical,
            columns: target_columns,
        })
    }

    fn pg_copy_in_convert_cell(
        &self,
        table_name: &str,
        column: &astersql_meta_model::ColumnInfo,
        pg_oid: u32,
        raw: Option<&str>,
    ) -> SessionResult<ast::ExprNode> {
        let Some(text) = raw else {
            if astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag()) {
                return Err(super::pg_schema::namespace_error(
                    "23502",
                    &format!(
                        "null value in column \"{}\" of relation \"{table_name}\" violates not-null constraint",
                        column.Name.O
                    ),
                ));
            }
            return Ok(ast::ExprNode::NullValue());
        };
        if text.contains('\0') {
            return Err(super::pg_schema::namespace_error(
                "22021",
                "invalid byte sequence for encoding \"UTF8\": 0x00",
            ));
        }
        match pg_oid {
            16 => {
                let parsed = match text
                    .trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'))
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" | "1" => true,
                    "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0" => {
                        false
                    }
                    _ => {
                        return Err(super::pg_schema::namespace_error(
                            "22P02",
                            &format!("invalid input syntax for type boolean: \"{text}\""),
                        ));
                    }
                };
                Ok(ast::NewValueExpr(parsed, "utf8mb4", "utf8mb4_bin"))
            }
            21 => {
                let value = astersql_expression::pg_cast_int2(Some(text))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?
                    .expect("non-null int2");
                Ok(ast::NewValueExpr(i64::from(value), "utf8mb4", "utf8mb4_bin"))
            }
            23 => {
                let value = astersql_expression::pg_cast_int4(Some(text))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?
                    .expect("non-null int4");
                Ok(ast::NewValueExpr(i64::from(value), "utf8mb4", "utf8mb4_bin"))
            }
            20 => {
                let value = astersql_expression::pg_cast_int8(Some(text))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?
                    .expect("non-null int8");
                Ok(ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin"))
            }
            700 => {
                let value = astersql_expression::pg_cast_float4(Some(text))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?
                    .expect("non-null float4");
                Ok(ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin"))
            }
            701 => {
                let value = astersql_expression::pg_cast_float8(Some(text))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?
                    .expect("non-null float8");
                Ok(ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin"))
            }
            1700 => {
                let numeric: astersql_types::pg_numeric::PgNumeric = text
                    .parse()
                    .map_err(|e: astersql_types::pg_numeric::PgNumericError| {
                        super::pg_schema::namespace_error(e.sqlstate(), &e.to_string())
                    })?;
                Ok(ast::NewValueExpr(
                    ast::ValueDatum::Decimal(numeric.to_string()),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            25 | 1042 | 1043 => Ok(ast::NewValueExpr(
                text.to_owned(),
                "utf8mb4",
                "utf8mb4_bin",
            )),
            17 => {
                let bytes = astersql_types::pg_array::bytea_text_input(text.as_bytes())
                    .map_err(|e| super::pg_schema::namespace_error(e.0, e.1))?;
                Ok(ast::NewValueExpr(
                    ast::ValueDatum::Bytes(bytes),
                    "binary",
                    "binary",
                ))
            }
            1082 => {
                let date_ctx = self.pg_date_context(None)?;
                let date =
                    astersql_types::pg_temporal::PgDate::parse_with_context(text, date_ctx)
                        .map_err(|e| {
                            super::pg_schema::namespace_error(e.sqlstate(), &e.to_string())
                        })?;
                Ok(ast::NewValueExpr(
                    date.to_string(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            1083 => {
                let time: astersql_types::pg_temporal::PgTime = text.parse().map_err(
                    |e: astersql_types::pg_temporal::PgTemporalError| {
                        super::pg_schema::namespace_error(e.sqlstate(), &e.to_string())
                    },
                )?;
                Ok(ast::NewValueExpr(
                    time.to_string(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            1114 => {
                let date_ctx = self.pg_date_context(None)?;
                let ts =
                    astersql_types::pg_temporal::PgTimestamp::parse_with_context(text, date_ctx)
                        .map_err(|e| {
                            super::pg_schema::namespace_error(e.sqlstate(), &e.to_string())
                        })?;
                Ok(ast::NewValueExpr(ts.to_string(), "utf8mb4", "utf8mb4_bin"))
            }
            1184 => {
                let ts = self.pg_timestamptz_input(text)?;
                Ok(ast::NewValueExpr(ts.to_string(), "utf8mb4", "utf8mb4_bin"))
            }
            1186 => {
                let interval: astersql_types::pg_temporal::PgInterval = text.parse().map_err(
                    |e: astersql_types::pg_temporal::PgTemporalError| {
                        super::pg_schema::namespace_error(e.sqlstate(), &e.to_string())
                    },
                )?;
                Ok(ast::NewValueExpr(
                    interval.to_string(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            2950 => {
                let uuid: astersql_types::pg_uuid::PgUuid =
                    text.parse().map_err(|e: astersql_types::pg_uuid::PgUuidError| {
                        super::pg_schema::namespace_error(e.sqlstate(), &e.to_string())
                    })?;
                Ok(ast::NewValueExpr(
                    uuid.to_string(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            114 => {
                let json = astersql_types::pg_json::PgJson::from_bytes(text.as_bytes())
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(ast::NewValueExpr(
                    json.as_str().to_owned(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            3802 => {
                let jsonb = astersql_types::pg_jsonb::PgJsonb::from_bytes(text.as_bytes())
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(ast::NewValueExpr(
                    jsonb.as_str().to_owned(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            _ => Err(super::pg_schema::namespace_error(
                "0A000",
                &format!(
                    "COPY FROM STDIN is not supported for column \"{}\" of this type",
                    column.Name.O
                ),
            )),
        }
    }

    /// Validate and stage decoded COPY IN text rows into the active handle
    /// without committing per packet. Any conversion error aborts the handle.
    pub fn pg_copy_in_push_rows(&self, rows: &[Vec<Option<String>>]) -> SessionResult<()> {
        let (display_table, columns) = {
            let guard = self.pg_copy_in.borrow();
            let Some(handle) = guard.as_ref() else {
                return Err(super::pg_schema::namespace_error(
                    "XX000",
                    "no active PostgreSQL COPY IN handle",
                ));
            };
            (handle.display_table.clone(), handle.columns.clone())
        };

        let mut converted_batch = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != columns.len() {
                *self.pg_copy_in.borrow_mut() = None;
                let msg = if row.len() < columns.len() {
                    format!(
                        "missing data for column \"{}\"",
                        columns[row.len()].0.Name.O
                    )
                } else {
                    "extra data after last expected column".to_owned()
                };
                return Err(super::pg_schema::namespace_error("22P04", &msg));
            }
            let mut expr_row = Vec::with_capacity(columns.len());
            for ((col_info, oid), cell) in columns.iter().zip(row.iter()) {
                match self.pg_copy_in_convert_cell(&display_table, col_info, *oid, cell.as_deref())
                {
                    Ok(expr) => expr_row.push(expr),
                    Err(error) => {
                        *self.pg_copy_in.borrow_mut() = None;
                        return Err(error);
                    }
                }
            }
            converted_batch.push(expr_row);
        }

        let mut guard = self.pg_copy_in.borrow_mut();
        let Some(handle) = guard.as_mut() else {
            return Err(super::pg_schema::namespace_error(
                "XX000",
                "no active PostgreSQL COPY IN handle",
            ));
        };
        handle.staged_rows.extend(converted_batch);
        Ok(())
    }

    fn pg_copy_in_convert_binary_cell(
        &self,
        table_name: &str,
        column: &astersql_meta_model::ColumnInfo,
        pg_oid: u32,
        raw: Option<&[u8]>,
    ) -> SessionResult<ast::ExprNode> {
        let Some(bytes) = raw else {
            if astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag()) {
                return Err(super::pg_schema::namespace_error(
                    "23502",
                    &format!(
                        "null value in column \"{}\" of relation \"{table_name}\" violates not-null constraint",
                        column.Name.O
                    ),
                ));
            }
            return Ok(ast::ExprNode::NullValue());
        };
        match pg_oid {
            16 => match bytes {
                [] => Err(super::pg_schema::namespace_error(
                    "08P01",
                    "insufficient data left in boolean field",
                )),
                [byte] => Ok(ast::NewValueExpr(*byte != 0, "utf8mb4", "utf8mb4_bin")),
                _ => Err(super::pg_schema::namespace_error(
                    "22P03",
                    "incorrect binary data format",
                )),
            },
            21 => {
                if bytes.len() < 2 {
                    return Err(super::pg_schema::namespace_error(
                        "08P01",
                        "insufficient data left in int2 field",
                    ));
                }
                let arr: [u8; 2] = bytes.try_into().map_err(|_| {
                    super::pg_schema::namespace_error("22P03", "incorrect binary data format")
                })?;
                let value = i16::from_be_bytes(arr);
                Ok(ast::NewValueExpr(i64::from(value), "utf8mb4", "utf8mb4_bin"))
            }
            23 => {
                if bytes.len() < 4 {
                    return Err(super::pg_schema::namespace_error(
                        "08P01",
                        "insufficient data left in int4 field",
                    ));
                }
                let arr: [u8; 4] = bytes.try_into().map_err(|_| {
                    super::pg_schema::namespace_error("22P03", "incorrect binary data format")
                })?;
                let value = i32::from_be_bytes(arr);
                Ok(ast::NewValueExpr(i64::from(value), "utf8mb4", "utf8mb4_bin"))
            }
            20 => {
                if bytes.len() < 8 {
                    return Err(super::pg_schema::namespace_error(
                        "08P01",
                        "insufficient data left in int8 field",
                    ));
                }
                let arr: [u8; 8] = bytes.try_into().map_err(|_| {
                    super::pg_schema::namespace_error("22P03", "incorrect binary data format")
                })?;
                let value = i64::from_be_bytes(arr);
                Ok(ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin"))
            }
            700 => {
                let bits = astersql_types::pg_array::float4_binary_input(bytes)
                    .map_err(|(state, msg)| super::pg_schema::namespace_error(state, msg))?;
                let value = f32::from_bits(bits);
                if value.is_finite() && !(value == 0.0 && value.is_sign_negative()) {
                    Ok(ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin"))
                } else {
                    Ok(pg_copy_in_cast_expr(
                        astersql_types::pg_array::float4_text(bits),
                        astersql_parser_mysql::r#type::TypeFloat,
                        ast::CastFunctionType::PostgreSQLFloat4,
                    ))
                }
            }
            701 => {
                let bits = astersql_types::pg_array::float8_binary_input(bytes)
                    .map_err(|(state, msg)| super::pg_schema::namespace_error(state, msg))?;
                let value = f64::from_bits(bits);
                if value.is_finite() && !(value == 0.0 && value.is_sign_negative()) {
                    Ok(ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin"))
                } else {
                    Ok(pg_copy_in_cast_expr(
                        astersql_types::pg_array::float8_text(bits),
                        astersql_parser_mysql::r#type::TypeDouble,
                        ast::CastFunctionType::PostgreSQLFloat8,
                    ))
                }
            }
            1700 => {
                let numeric = astersql_types::pg_numeric::PgNumeric::from_binary(bytes)
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(ast::NewValueExpr(
                    ast::ValueDatum::Decimal(numeric.to_string()),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            25 | 1042 | 1043 => {
                let text = std::str::from_utf8(bytes).map_err(|_| {
                    super::pg_schema::namespace_error(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\"",
                    )
                })?;
                if text.contains('\0') {
                    return Err(super::pg_schema::namespace_error(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\": 0x00",
                    ));
                }
                Ok(ast::NewValueExpr(
                    text.to_owned(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            17 => Ok(ast::NewValueExpr(
                ast::ValueDatum::Bytes(bytes.to_vec()),
                "binary",
                "binary",
            )),
            1082 => {
                let date = astersql_types::pg_temporal::PgDate::from_binary(bytes)
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(pg_copy_in_cast_expr(
                    date.to_string(),
                    astersql_parser_mysql::r#type::TypeDate,
                    ast::CastFunctionType::Cast,
                ))
            }
            1083 => {
                let time = astersql_types::pg_temporal::PgTime::from_binary(bytes)
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?
                    .round_precision(column.GetDecimal());
                Ok(ast::NewValueExpr(
                    time.to_string(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            1114 => {
                let ts = astersql_types::pg_temporal::PgTimestamp::from_binary(bytes)
                    .and_then(|v| v.round_precision(column.GetDecimal()))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(pg_copy_in_cast_expr(
                    ts.to_string(),
                    astersql_parser_mysql::r#type::TypeDatetime,
                    ast::CastFunctionType::Cast,
                ))
            }
            1184 => {
                let ts = astersql_types::pg_temporal::PgTimestampTz::from_binary(bytes)
                    .and_then(|v| v.round_precision(column.GetDecimal()))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(pg_copy_in_cast_expr(
                    ts.to_string(),
                    astersql_parser_mysql::r#type::TypePgTimestampTz,
                    ast::CastFunctionType::Cast,
                ))
            }
            1186 => {
                let interval = astersql_types::pg_temporal::PgInterval::from_binary(bytes)
                    .and_then(|v| v.apply_typmod(column.GetFlen(), column.GetDecimal()))
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(pg_copy_in_cast_expr(
                    interval.to_string(),
                    astersql_parser_mysql::r#type::TypePgInterval,
                    ast::CastFunctionType::Cast,
                ))
            }
            114 => {
                let json = astersql_types::pg_json::PgJson::from_bytes(bytes)
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(ast::NewValueExpr(
                    json.as_str().to_owned(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            3802 => {
                let Some((&version, document)) = bytes.split_first() else {
                    return Err(super::pg_schema::namespace_error(
                        "08P01",
                        "insufficient data left in JSONB field",
                    ));
                };
                if version != 1 {
                    return Err(super::pg_schema::namespace_error(
                        "XX000",
                        &format!("unsupported jsonb version number {version}"),
                    ));
                }
                let jsonb = astersql_types::pg_jsonb::PgJsonb::from_bytes(document)
                    .map_err(|e| super::pg_schema::namespace_error(e.sqlstate(), &e.to_string()))?;
                Ok(ast::NewValueExpr(
                    jsonb.as_str().to_owned(),
                    "utf8mb4",
                    "utf8mb4_bin",
                ))
            }
            _ => Err(super::pg_schema::namespace_error(
                "0A000",
                &format!(
                    "COPY FROM STDIN is not supported for column \"{}\" of this type",
                    column.Name.O
                ),
            )),
        }
    }

    /// Validate and stage decoded COPY IN binary rows into the active handle
    /// without committing per packet or falling back to text codecs.
    /// Any conversion error aborts the handle.
    pub fn pg_copy_in_push_binary_rows(
        &self,
        rows: &[Vec<Option<Vec<u8>>>],
    ) -> SessionResult<()> {
        let (display_table, columns) = {
            let guard = self.pg_copy_in.borrow();
            let Some(handle) = guard.as_ref() else {
                return Err(super::pg_schema::namespace_error(
                    "XX000",
                    "no active PostgreSQL COPY IN handle",
                ));
            };
            (handle.display_table.clone(), handle.columns.clone())
        };

        let mut converted_batch = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != columns.len() {
                *self.pg_copy_in.borrow_mut() = None;
                return Err(super::pg_schema::namespace_error(
                    "22P04",
                    &format!(
                        "row field count is {}, expected {}",
                        row.len(),
                        columns.len()
                    ),
                ));
            }
            let mut expr_row = Vec::with_capacity(columns.len());
            for ((col_info, oid), cell) in columns.iter().zip(row.iter()) {
                match self.pg_copy_in_convert_binary_cell(
                    &display_table,
                    col_info,
                    *oid,
                    cell.as_deref(),
                ) {
                    Ok(expr) => expr_row.push(expr),
                    Err(error) => {
                        *self.pg_copy_in.borrow_mut() = None;
                        return Err(error);
                    }
                }
            }
            converted_batch.push(expr_row);
        }

        let mut guard = self.pg_copy_in.borrow_mut();
        let Some(handle) = guard.as_mut() else {
            return Err(super::pg_schema::namespace_error(
                "XX000",
                "no active PostgreSQL COPY IN handle",
            ));
        };
        handle.staged_rows.extend(converted_batch);
        Ok(())
    }

    /// Atomically apply all staged COPY IN rows through `execute_relational_insert_with_load_counts`.
    pub fn pg_copy_in_finish(&self) -> SessionResult<u64> {
        let Some(handle) = self.pg_copy_in.borrow_mut().take() else {
            return Err(super::pg_schema::namespace_error(
                "XX000",
                "no active PostgreSQL COPY IN handle",
            ));
        };
        if self.sql_killer.HandleSignal().is_err() {
            return Err(SessionError::new("Query execution was interrupted"));
        }
        if self.state.borrow().transaction_stale_read_ts.is_some() {
            return Err(SessionError::new(
                "cannot execute write statement in a read-only staleness transaction",
            ));
        }
        if handle.staged_rows.is_empty() {
            return Ok(0);
        }
        let table_refs = ast::TableRefsClause {
            TableRefs: ast::Join {
                Left: Some(Box::new(ast::ResultSetNode::TableSource(
                    ast::TableSource {
                        Source: ast::TableName {
                            Schema: ast::NewCIStr(handle.database),
                            Name: ast::NewCIStr(handle.physical_table.clone()),
                            PostgreSQLParts: vec![ast::PostgreSQLIdentifier {
                                Original: handle.physical_table.clone(),
                                Decoded: handle.physical_table.clone(),
                                Quoted: true,
                                Lookup: handle.physical_table,
                                Span: (0, 0),
                            }],
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        };
        let insert_columns = handle
            .columns
            .iter()
            .map(|(col, _)| ast::ColumnName {
                Name: col.Name.clone(),
                PostgreSQLParts: vec![ast::PostgreSQLIdentifier {
                    Original: col.Name.O.clone(),
                    Decoded: col.Name.O.clone(),
                    Quoted: true,
                    Lookup: col.Name.L.clone(),
                    Span: (0, 0),
                }],
                ..Default::default()
            })
            .collect();
        let insert = ast::InsertStmt {
            Table: Some(table_refs),
            Columns: insert_columns,
            Lists: handle.staged_rows,
            PostgreSQLOverrideSystem: true,
            ..Default::default()
        };
        let plan = crate::dml_runtime::PlanInsert(&insert)?;
        let (copied_rows, _) =
            self.execute_relational_insert_with_load_counts(&insert, plan, false, None, None)?;
        Ok(copied_rows)
    }

    /// Release any active COPY IN handle without applying staged rows.
    pub fn pg_copy_in_abort(&self) {
        *self.pg_copy_in.borrow_mut() = None;
    }
}

/// Single cell read by a PostgreSQL COPY OUT streaming session handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PgCopyOutCell {
    Null,
    Text(String),
    Bytes(Vec<u8>),
}

/// Prepared relation metadata returned when opening a PostgreSQL COPY OUT handle.
#[derive(Clone, Debug)]
pub struct PgCopyOutTarget {
    pub database: String,
    pub physical_table: String,
    pub fields: Vec<ConcreteResultField>,
}

enum PgCopyOutSnapshot {
    /// Fixed MVCC snapshot version (autocommit statement snapshot, stale/explicit
    /// read_ts, or read-only READ-COMMITTED statement snapshot).
    Version(kv::Version),
    /// Active REPEATABLE-READ transaction (`state.transaction.as_ref()` merges
    /// the transaction snapshot with its local write buffer).
    ActiveTransaction,
    /// Active READ-COMMITTED transaction with local writes in this table's
    /// record ranges: streams from the statement's latest snapshot version while
    /// merging the transaction's local mem-buffer delta (empty value = tombstone).
    ReadCommittedOverlay {
        version: kv::Version,
        local_writes: BTreeMap<Vec<u8>, Vec<u8>>,
    },
}

/// Active PostgreSQL COPY OUT streaming read handle owned by the session.
/// Reads real rows incrementally in bounded KV cursor chunks without
/// materializing the full table.
pub(super) struct PgCopyOutHandle {
    table: astersql_meta_model::TableInfo,
    fields: HashMap<i64, Box<astersql_tablecodec::types::FieldType>>,
    selected_columns: Vec<astersql_meta_model::ColumnInfo>,
    ranges: VecDeque<(kv::Key, kv::Key)>,
    snapshot: PgCopyOutSnapshot,
}

fn pg_copy_out_system_relation_rejection(table: &str) -> Option<(&'static str, String)> {
    if matches!(
        table,
        "pg_indexes"
            | "pg_settings"
            | "pg_roles"
            | "pg_user"
            | "pg_shadow"
            | "pg_views"
            | "pg_tables"
            | "pg_matviews"
            | "pg_sequences"
            | "pg_locks"
            | "pg_stat_activity"
    ) {
        return Some(("42809", format!("cannot copy from view \"{table}\"")));
    }
    if super::pg_table::PG_SYSTEM_RELATIONS
        .iter()
        .any(|(name, _)| *name == table)
    {
        return Some((
            "0A000",
            format!("COPY TO STDOUT from system catalog \"{table}\" is not supported"),
        ));
    }
    None
}

fn read_copy_out_chunk_from_retriever(
    retriever: &dyn kv::Retriever,
    ranges: &mut VecDeque<(kv::Key, kv::Key)>,
    limit: usize,
) -> SessionResult<Vec<(kv::Key, Vec<u8>)>> {
    let mut out = Vec::with_capacity(limit.min(256));
    while out.len() < limit {
        let Some((lower, upper)) = ranges.front_mut() else {
            break;
        };
        if lower.Cmp(upper) >= 0 {
            ranges.pop_front();
            continue;
        }
        let mut iterator = retriever
            .Iter(lower.clone(), Some(upper.clone()))
            .map_err(|error| session_error("scan COPY TO rows", error))?;
        let mut exhausted_range = true;
        let mut last_key: Option<kv::Key> = None;
        while iterator.Valid() {
            let key = iterator.Key();
            let val = iterator.Value();
            last_key = Some(key.clone());
            out.push((key, val));
            if out.len() >= limit {
                exhausted_range = false;
                break;
            }
            if let Err(error) = iterator.Next() {
                iterator.Close();
                return Err(session_error("advance COPY TO rows", error));
            }
        }
        iterator.Close();
        if exhausted_range {
            ranges.pop_front();
        } else if let Some(key) = last_key {
            *lower = key.Next();
        } else {
            ranges.pop_front();
        }
    }
    Ok(out)
}

fn read_copy_out_chunk_rc_overlay(
    snapshot: &dyn kv::Retriever,
    local_writes: &BTreeMap<Vec<u8>, Vec<u8>>,
    ranges: &mut VecDeque<(kv::Key, kv::Key)>,
    limit: usize,
) -> SessionResult<Vec<(kv::Key, Vec<u8>)>> {
    let mut out = Vec::with_capacity(limit.min(256));
    while out.len() < limit {
        let Some((lower, upper)) = ranges.front_mut() else {
            break;
        };
        if lower.Cmp(upper) >= 0 {
            ranges.pop_front();
            continue;
        }
        let mut snap_iter = snapshot
            .Iter(lower.clone(), Some(upper.clone()))
            .map_err(|error| session_error("scan COPY TO RC snapshot rows", error))?;
        let mut local_iter = local_writes
            .range(lower.0.clone()..upper.0.clone())
            .peekable();
        let mut exhausted_range = true;
        let mut last_key: Option<kv::Key> = None;
        while out.len() < limit {
            let snap_valid = snap_iter.Valid();
            let local_peek = local_iter.peek().copied();
            match (snap_valid, local_peek) {
                (false, None) => break,
                (true, None) => {
                    let key = snap_iter.Key();
                    let val = snap_iter.Value();
                    last_key = Some(key.clone());
                    out.push((key, val));
                    if out.len() >= limit {
                        exhausted_range = false;
                        break;
                    }
                    if let Err(error) = snap_iter.Next() {
                        snap_iter.Close();
                        return Err(session_error("advance COPY TO RC snapshot rows", error));
                    }
                }
                (false, Some((lk, lv))) => {
                    local_iter.next();
                    if !lv.is_empty() {
                        let key = kv::Key(lk.clone());
                        last_key = Some(key.clone());
                        out.push((key, lv.clone()));
                        if out.len() >= limit {
                            exhausted_range = false;
                            break;
                        }
                    }
                }
                (true, Some((lk, lv))) => {
                    let sk = snap_iter.Key();
                    match lk.as_slice().cmp(sk.0.as_slice()) {
                        std::cmp::Ordering::Less => {
                            local_iter.next();
                            if !lv.is_empty() {
                                let key = kv::Key(lk.clone());
                                last_key = Some(key.clone());
                                out.push((key, lv.clone()));
                                if out.len() >= limit {
                                    exhausted_range = false;
                                    break;
                                }
                            }
                        }
                        std::cmp::Ordering::Equal => {
                            local_iter.next();
                            if let Err(error) = snap_iter.Next() {
                                snap_iter.Close();
                                return Err(session_error(
                                    "advance COPY TO RC snapshot rows",
                                    error,
                                ));
                            }
                            if !lv.is_empty() {
                                let key = kv::Key(lk.clone());
                                last_key = Some(key.clone());
                                out.push((key, lv.clone()));
                                if out.len() >= limit {
                                    exhausted_range = false;
                                    break;
                                }
                            }
                        }
                        std::cmp::Ordering::Greater => {
                            let sv = snap_iter.Value();
                            last_key = Some(sk.clone());
                            out.push((sk, sv));
                            if out.len() >= limit {
                                exhausted_range = false;
                                break;
                            }
                            if let Err(error) = snap_iter.Next() {
                                snap_iter.Close();
                                return Err(session_error(
                                    "advance COPY TO RC snapshot rows",
                                    error,
                                ));
                            }
                        }
                    }
                }
            }
        }
        snap_iter.Close();
        if exhausted_range {
            ranges.pop_front();
        } else if let Some(key) = last_key {
            *lower = key.Next();
        } else {
            ranges.pop_front();
        }
    }
    Ok(out)
}

impl ConcreteSession {
    /// Open a PostgreSQL COPY OUT streaming read handle after resolving the
    /// relation, verifying object kind, columns, and SELECT privileges before `H`.
    pub fn pg_copy_out_begin(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
        table: &str,
        columns: Option<&[(String, bool)]>,
    ) -> SessionResult<PgCopyOutTarget> {
        *self.pg_copy_out.borrow_mut() = None;
        self.sql_killer
            .HandleSignal()
            .map_err(|error| session_error("COPY TO interrupted", error))?;
        self.begin_pg_date_statement();

        let current_db = self.current_database();
        if current_db.is_empty() {
            return Err(super::pg_schema::namespace_error(
                "3D000",
                "no current database selected",
            ));
        }
        if let Some(requested_db) = database
            && requested_db != current_db
        {
            return Err(super::pg_schema::namespace_error(
                "0A000",
                "cross-database references are not implemented",
            ));
        }

        if schema == Some("pg_catalog") {
            let facts = self.pg_namespace_facts()?;
            let fact = facts
                .iter()
                .find(|f| f.name == "pg_catalog")
                .ok_or_else(|| {
                    super::pg_schema::namespace_error("42P01", "relation does not exist")
                })?;
            if !fact.usage {
                return Err(super::pg_schema::namespace_error(
                    "42501",
                    "permission denied for schema",
                ));
            }
            if let Some((state, message)) = pg_copy_out_system_relation_rejection(table) {
                return Err(super::pg_schema::namespace_error(state, &message));
            }
            return Err(super::pg_schema::namespace_error(
                "42P01",
                "relation does not exist",
            ));
        }

        if schema == Some("information_schema") {
            let facts = self.pg_namespace_facts()?;
            let fact = facts
                .iter()
                .find(|f| f.name == "information_schema")
                .ok_or_else(|| {
                    super::pg_schema::namespace_error("42P01", "relation does not exist")
                })?;
            if !fact.usage {
                return Err(super::pg_schema::namespace_error(
                    "42501",
                    "permission denied for schema",
                ));
            }
            if pg_copy_is_information_schema_view(table) {
                return Err(super::pg_schema::namespace_error(
                    "42809",
                    &format!("cannot copy from view \"{table}\""),
                ));
            }
        }

        let physical = match self.pg_bind_relation(schema, table, false) {
            Ok(physical) => physical,
            Err(error) => {
                if error
                    .pg_function_error()
                    .is_some_and(|e| e.state == "42P01")
                {
                    if self.pg_has_index_named(&current_db, schema, table)? {
                        return Err(super::pg_schema::namespace_error(
                            "42809",
                            &format!("cannot copy from non-table relation \"{table}\""),
                        ));
                    }
                    if schema.is_none()
                        && let Some((state, message)) = pg_copy_out_system_relation_rejection(table)
                    {
                        return Err(super::pg_schema::namespace_error(state, &message));
                    }
                }
                return Err(error);
            }
        };

        let table_info = self
            .resolve_runtime_table(&current_db, &physical)
            .ok_or_else(|| super::pg_schema::namespace_error("42P01", "relation does not exist"))?;
        if table_info.IsView() || table_info.PostgreSQLView.is_some() {
            return Err(super::pg_schema::namespace_error(
                "42809",
                &format!("cannot copy from view \"{table}\""),
            ));
        }
        if table_info.Sequence.is_some() {
            return Err(super::pg_schema::namespace_error(
                "42809",
                &format!("cannot copy from sequence \"{table}\""),
            ));
        }
        if table_info.Partition.is_some() {
            return Err(super::pg_schema::namespace_error(
                "0A000",
                &format!("COPY TO STDOUT is not supported for partitioned table \"{table}\""),
            ));
        }

        let mut selected_columns = Vec::new();
        if let Some(requested) = columns {
            let mut seen = HashSet::new();
            for (col_name, _quoted) in requested {
                let col_info = table_info
                    .Columns
                    .iter()
                    .find(|c| {
                        c.State == astersql_meta_model::StatePublic
                            && !c.Hidden
                            && c.Name.O == *col_name
                    })
                    .ok_or_else(|| {
                        super::pg_schema::namespace_error(
                            "42703",
                            &format!(
                                "column \"{col_name}\" of relation \"{table}\" does not exist"
                            ),
                        )
                    })?;
                if !seen.insert(col_info.ID) {
                    return Err(super::pg_schema::namespace_error(
                        "42701",
                        &format!("column \"{}\" specified more than once", col_info.Name.O),
                    ));
                }
                selected_columns.push(col_info.clone());
            }
        } else {
            for col_info in table_info.Columns.iter().filter(|c| {
                c.State == astersql_meta_model::StatePublic && !c.Hidden && !c.IsGenerated()
            }) {
                selected_columns.push(col_info.clone());
            }
        }

        // Enforce real PG table/column SELECT privileges (bit 2) before checking
        // generated-column / type-capability gates and before emitting H.
        match self.pg_table_model_access(&table_info, 2)? {
            Some(true) => {}
            Some(false) => {
                let col_names = selected_columns
                    .iter()
                    .map(|col| col.Name.O.clone())
                    .collect::<Vec<_>>();
                if col_names.is_empty()
                    || !self.pg_column_model_access(&table_info, &col_names, 2)?
                {
                    return Err(super::pg_schema::namespace_error(
                        "42501",
                        &format!("permission denied for table {table}"),
                    ));
                }
            }
            None => {
                if self.local_temporary_table(&current_db, &physical).is_some() {
                    let owner = table_info.PostgreSQLOwner.ok_or_else(|| {
                        super::pg_schema::namespace_error(
                            "0A000",
                            "temporary relation owner is unavailable",
                        )
                    })?;
                    let facts = self.pg_role_facts()?;
                    let actor = self.pg_schema_identity();
                    let member = facts
                        .iter()
                        .find(|f| f.name == actor)
                        .ok_or_else(|| {
                            super::pg_schema::namespace_error("42704", "role does not exist")
                        })?
                        .oid;
                    if actor != "root"
                        && !super::pg_database::pg_role_reachable(&facts, member, owner, "USAGE")?
                    {
                        return Err(super::pg_schema::namespace_error(
                            "42501",
                            &format!("permission denied for table {table}"),
                        ));
                    }
                } else if let (Some(user), Some(host)) = (
                    self.login_user.as_deref(),
                    self.authenticated_host.as_deref(),
                ) {
                    let privileges = runtime_privilege_handle(&self.domain).Get();
                    let active_roles = self.active_roles.borrow();
                    if !privileges.RequestVerification(
                        &active_roles,
                        user,
                        host,
                        &current_db,
                        &physical,
                        "",
                        astersql_privilege_privileges::SelectPriv,
                    ) {
                        return Err(super::pg_schema::namespace_error(
                            "42501",
                            &format!("permission denied for table {table}"),
                        ));
                    }
                }
            }
        }

        if columns.is_some() {
            for col_info in &selected_columns {
                if col_info.IsGenerated() {
                    return Err(super::pg_schema::namespace_error(
                        "0A000",
                        &format!("cannot copy from generated column \"{}\"", col_info.Name.O),
                    ));
                }
            }
        }

        let result_fields: Vec<ConcreteResultField> = selected_columns
            .iter()
            .map(|col_info| ConcreteResultField {
                column_origin: relational_column_origin(&table_info, col_info),
                column: col_info.clone(),
                column_as_name: ast::NewCIStr(&col_info.Name.O),
                table_name: table_info.Name.clone(),
                table_as_name: table_info.Name.clone(),
                db_name: ast::NewCIStr(&current_db),
            })
            .collect();

        let ranges: VecDeque<(kv::Key, kv::Key)> = relational_row_scan_ranges(&table_info, None)
            .into_iter()
            .map(|(lower, upper, _)| (lower, upper))
            .collect();

        let snapshot = {
            let state = self.state.borrow();
            if let Some(read_ts) = state
                .transaction_stale_read_ts
                .or(state.snapshot_read_ts)
                .or(state.session_stale_read_ts)
                .or_else(|| {
                    (state.enable_external_ts_read && state.external_read_ts != 0)
                        .then_some(state.external_read_ts)
                })
            {
                PgCopyOutSnapshot::Version(kv::NewVersion(read_ts))
            } else if state.transaction.is_some()
                && state
                    .transaction_isolation
                    .replace(['-', '_', ' '], "")
                    .eq_ignore_ascii_case("READCOMMITTED")
            {
                drop(state);
                let version = self
                    .domain
                    .storage()
                    .with_storage(|store| self.latest_relational_version(store))?;
                let state = self.state.borrow();
                let mut local_writes = BTreeMap::new();
                if let Some(transaction) = state.transaction.as_ref() {
                    let buffer = transaction.GetMemBuffer();
                    if buffer.Len() != 0 {
                        // Extract ONLY the transaction's local mem-buffer delta
                        // (including delete tombstones as empty Vec<u8>) rather
                        // than calling `buffer.Iter`, which on mockstorage scans
                        // the full start_ts snapshot merged with writes.
                        buffer.InspectStage(kv::InvalidStagingHandle, &mut |key, _flags, value| {
                            if ranges.iter().any(|(lower, upper)| {
                                key.0.as_slice() >= lower.0.as_slice()
                                    && key.0.as_slice() < upper.0.as_slice()
                            }) {
                                local_writes.insert(key.0, value);
                            }
                        });
                    }
                }
                if local_writes.is_empty() {
                    PgCopyOutSnapshot::Version(version)
                } else {
                    PgCopyOutSnapshot::ReadCommittedOverlay {
                        version,
                        local_writes,
                    }
                }
            } else if state.transaction.is_some() {
                PgCopyOutSnapshot::ActiveTransaction
            } else {
                drop(state);
                let version = self.domain.storage().with_storage(|store| {
                    store
                        .CurrentVersion("global")
                        .map_err(|error| session_error("get COPY TO snapshot version", error))
                })?;
                PgCopyOutSnapshot::Version(version)
            }
        };

        let fields: HashMap<i64, Box<astersql_tablecodec::types::FieldType>> = table_info
            .Columns
            .iter()
            .map(|column| (column.ID, Box::new(column.FieldType.clone())))
            .collect();

        *self.pg_copy_out.borrow_mut() = Some(PgCopyOutHandle {
            table: table_info,
            fields,
            selected_columns,
            ranges,
            snapshot,
        });

        Ok(PgCopyOutTarget {
            database: current_db,
            physical_table: physical,
            fields: result_fields,
        })
    }

    fn decode_pg_copy_out_row(
        &self,
        table: &astersql_meta_model::TableInfo,
        fields: &HashMap<i64, Box<astersql_tablecodec::types::FieldType>>,
        selected_columns: &[astersql_meta_model::ColumnInfo],
        key: kv::Key,
        value: &[u8],
    ) -> SessionResult<Vec<PgCopyOutCell>> {
        let (_, handle) =
            astersql_tablecodec::DecodeRecordKey(astersql_tablecodec::kv::Key(key.0))
                .map_err(|error| session_error("decode COPY TO record key", error))?;
        let (_, row) = decode_relational_row_value(table, fields, handle.as_ref(), value)?;
        let mut cells = Vec::with_capacity(selected_columns.len());
        for column in selected_columns {
            let raw = row.get(&column.Name.L).and_then(Option::as_ref).cloned();
            let cell = match raw {
                None => PgCopyOutCell::Null,
                Some(val) => {
                    if column.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz {
                        match self
                            .pg_timestamptz_relational_value(Some(val), column.GetDecimal())?
                        {
                            Some(formatted) => PgCopyOutCell::Text(formatted),
                            None => PgCopyOutCell::Null,
                        }
                    } else if is_binary_string_column(column) {
                        let bytes =
                            binary_runtime_bytes(&val).unwrap_or_else(|| val.into_bytes());
                        PgCopyOutCell::Bytes(bytes)
                    } else if column.GetType() == astersql_parser_mysql::r#type::TypeLong
                        && column.FieldType.IsPostgreSQLDeclaration()
                    {
                        let n = astersql_expression::pg_cast_int4(Some(&val)).map_err(|error| {
                            SessionError::with_source(
                                error.to_string(),
                                astersql_errors::SharedError::new(error),
                            )
                        })?;
                        match n {
                            Some(v) => PgCopyOutCell::Text(v.to_string()),
                            None => PgCopyOutCell::Null,
                        }
                    } else if column.GetType() == astersql_parser_mysql::r#type::TypeBit {
                        if let Some(hex) = val
                            .strip_prefix("0x")
                            .or_else(|| val.strip_prefix("0X"))
                            && hex.len() % 2 == 0
                            && hex.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            let bytes = hex
                                .as_bytes()
                                .chunks(2)
                                .map(|chunk| {
                                    let high = (chunk[0] as char).to_digit(16).unwrap_or(0);
                                    let low = (chunk[1] as char).to_digit(16).unwrap_or(0);
                                    ((high << 4) | low) as u8
                                })
                                .collect::<Vec<_>>();
                            PgCopyOutCell::Text(String::from_utf8_lossy(&bytes).into_owned())
                        } else {
                            PgCopyOutCell::Text(val)
                        }
                    } else {
                        PgCopyOutCell::Text(val)
                    }
                }
            };
            cells.push(cell);
        }
        Ok(cells)
    }

    /// Read the next bounded chunk of real rows from the active COPY OUT handle.
    /// Returns an empty `Vec` once the table scan is exhausted and releases the handle.
    pub fn pg_copy_out_next_batch(
        &self,
        max_rows: usize,
    ) -> SessionResult<Vec<Vec<PgCopyOutCell>>> {
        self.sql_killer
            .HandleSignal()
            .map_err(|error| session_error("COPY TO interrupted", error))?;
        let Some(mut handle) = self.pg_copy_out.borrow_mut().take() else {
            return Ok(Vec::new());
        };
        if handle.ranges.is_empty() {
            return Ok(Vec::new());
        }
        let batch_limit = max_rows.max(1);
        let raw_entries = match &handle.snapshot {
            PgCopyOutSnapshot::Version(version) => {
                let version = *version;
                self.domain.storage().with_storage(|store| {
                    let snapshot = self.cached_table_snapshot(store, &handle.table, version);
                    read_copy_out_chunk_from_retriever(
                        snapshot.as_ref(),
                        &mut handle.ranges,
                        batch_limit,
                    )
                })?
            }
            PgCopyOutSnapshot::ActiveTransaction => {
                let state = self.state.borrow();
                let Some(transaction) = state.transaction.as_ref() else {
                    return Err(SessionError::new(
                        "COPY TO transaction is no longer active",
                    ));
                };
                read_copy_out_chunk_from_retriever(
                    transaction.as_ref(),
                    &mut handle.ranges,
                    batch_limit,
                )?
            }
            PgCopyOutSnapshot::ReadCommittedOverlay {
                version,
                local_writes,
            } => {
                let version = *version;
                self.domain.storage().with_storage(|store| {
                    let snapshot = self.cached_table_snapshot(store, &handle.table, version);
                    read_copy_out_chunk_rc_overlay(
                        snapshot.as_ref(),
                        local_writes,
                        &mut handle.ranges,
                        batch_limit,
                    )
                })?
            }
        };

        let mut rows = Vec::with_capacity(raw_entries.len());
        for (key, value) in raw_entries {
            self.sql_killer
                .HandleSignal()
                .map_err(|error| session_error("COPY TO interrupted", error))?;
            rows.push(self.decode_pg_copy_out_row(
                &handle.table,
                &handle.fields,
                &handle.selected_columns,
                key,
                &value,
            )?);
        }

        if !handle.ranges.is_empty() {
            *self.pg_copy_out.borrow_mut() = Some(handle);
        }
        Ok(rows)
    }

    /// Release any active COPY OUT handle.
    pub fn pg_copy_out_close(&self) {
        *self.pg_copy_out.borrow_mut() = None;
    }
}
