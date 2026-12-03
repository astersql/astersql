// Copyright 2026 AsterSQL.

//! MySQL statement clocks and session-local evaluation of UTC timestamps.

use super::session::RuntimeTimeZone;
use super::*;
use astersql_parser_mysql::r#type::{HasOnUpdateNowFlag, TypeDatetime, TypeTimestamp};
use astersql_types::time::{BasicTimeContext, ParseDatetime, ParseTime, StrictContext};
use chrono::{NaiveDateTime, TimeZone};

fn local_to_utc(value: NaiveDateTime, zone: RuntimeTimeZone) -> Option<DateTime<Utc>> {
    match zone {
        RuntimeTimeZone::Named(zone) => zone
            .from_local_datetime(&value)
            .earliest()
            .map(|value| value.with_timezone(&Utc)),
        RuntimeTimeZone::Fixed(zone) => zone
            .from_local_datetime(&value)
            .single()
            .map(|value| value.with_timezone(&Utc)),
    }
}

fn format_wall_time(value: NaiveDateTime, fsp: i32) -> String {
    let mut text = value.format("%Y-%m-%d %H:%M:%S").to_string();
    if fsp > 0 {
        let micros = format!("{:06}", value.and_utc().timestamp_subsec_micros());
        text.push('.');
        text.push_str(&micros[..fsp.min(6) as usize]);
    }
    text
}

pub(super) fn timestamp_function(value: &str) -> SessionResult<String> {
    ParseDatetime(&StrictContext, value)
        .map(|value| value.String())
        .map_err(|error| session_error("evaluate TIMESTAMP", error))
}

pub(super) fn timestamp_from_storage(text: &str, zone: RuntimeTimeZone) -> SessionResult<String> {
    let value = ParseDatetime(&StrictContext, text)
        .map_err(|error| session_error("decode TIMESTAMP", error))?;
    if value.IsZero() {
        return Ok(value.String());
    }
    let utc = value
        .GoTime(chrono_tz::UTC)
        .map_err(|error| session_error("decode TIMESTAMP", error))?;
    let local = match zone {
        RuntimeTimeZone::Named(zone) => utc.with_timezone(&zone).naive_local(),
        RuntimeTimeZone::Fixed(zone) => utc.with_timezone(&zone).naive_local(),
    };
    Ok(format_wall_time(local, value.Fsp()))
}

pub(super) fn timestamp_for_storage(
    text: &str,
    fsp: isize,
    zone: RuntimeTimeZone,
) -> SessionResult<String> {
    let context = BasicTimeContext {
        location: match zone {
            RuntimeTimeZone::Named(zone) => zone,
            RuntimeTimeZone::Fixed(_) => chrono_tz::UTC,
        },
        ..Default::default()
    };
    let value = ParseTime(&context, text, TypeDatetime, fsp.clamp(0, 6) as i32)
        .map_err(|error| session_error("convert TIMESTAMP", error))?;
    if value.IsZero() {
        return Ok(value.String());
    }
    let wall = value
        .GoTime(chrono_tz::UTC)
        .map_err(|error| session_error("convert TIMESTAMP", error))?
        .naive_utc();
    let utc = local_to_utc(wall, zone)
        .ok_or_else(|| SessionError::new(format!("Incorrect TIMESTAMP value: {text}")))?;
    let formatted = format_wall_time(utc.naive_utc(), value.Fsp());
    ParseTime(&StrictContext, &formatted, TypeTimestamp, value.Fsp())
        .map(|value| value.String())
        .map_err(|error| session_error("convert TIMESTAMP", error))
}

pub(super) fn timestamp_generation(expression: &ast::ExprNode) -> bool {
    match &expression.Kind {
        ast::ExprKind::Parentheses(inner) => timestamp_generation(inner),
        ast::ExprKind::Function { FnName, .. } => {
            matches!(FnName.L.as_str(), "timestamp" | "date_format")
        }
        _ => false,
    }
}

impl ConcreteSession {
    pub(super) fn mysql_unix_timestamp(&self, text: &str) -> String {
        let zone = *self.time_zone.borrow();
        let context = BasicTimeContext {
            location: match zone {
                RuntimeTimeZone::Named(zone) => zone,
                RuntimeTimeZone::Fixed(_) => chrono_tz::UTC,
            },
            ..Default::default()
        };
        let Some((instant, fsp)) = ParseDatetime(&context, text)
            .ok()
            .and_then(|value| Some((value.GoTime(chrono_tz::UTC).ok()?, value.Fsp())))
            .and_then(|(wall, fsp)| Some((local_to_utc(wall.naive_utc(), zone)?, fsp)))
            .filter(|(instant, _)| {
                // MySQL extends UNIX_TIMESTAMP's upper bound through the year 3001.
                (1_000_000..=32_536_771_199_999_999).contains(&instant.timestamp_micros())
            })
        else {
            return "0".to_owned();
        };
        let mut seconds = instant.timestamp().to_string();
        if fsp > 0 {
            let micros = format!("{:06}", instant.timestamp_subsec_micros());
            seconds.push('.');
            seconds.push_str(&micros[..fsp.min(6) as usize]);
        }
        seconds
    }

    pub(super) fn mysql_statement_timestamp(&self) -> f64 {
        self.state.borrow().timestamp_override.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
        })
    }

    pub(super) fn mysql_timestamp_expression_row(
        &self,
        table: &astersql_meta_model::TableInfo,
        row: &HashMap<String, Option<String>>,
    ) -> SessionResult<HashMap<String, Option<String>>> {
        let mut localized = row.clone();
        let zone = *self.time_zone.borrow();
        for column in table
            .Columns
            .iter()
            .filter(|column| column.GetType() == TypeTimestamp)
        {
            if let Some(Some(value)) = localized.get_mut(&column.Name.L) {
                *value = timestamp_from_storage(value, zone)?;
            }
        }
        Ok(localized)
    }

    pub(super) fn apply_mysql_on_update_timestamp<'a>(
        &self,
        table: &astersql_meta_model::TableInfo,
        original: &HashMap<String, Option<String>>,
        updated: &mut HashMap<String, Option<String>>,
        assigned: impl Clone + Iterator<Item = &'a str>,
        statement_timestamp: f64,
    ) -> SessionResult<()> {
        if self.sql_dialect() != ast::SqlDialect::MySQL
            || !table.Columns.iter().any(|column| {
                !column.IsGenerated() && original.get(&column.Name.L) != updated.get(&column.Name.L)
            })
        {
            return Ok(());
        }
        for column in table.Columns.iter().filter(|column| {
            matches!(column.GetType(), TypeTimestamp | TypeDatetime)
                && HasOnUpdateNowFlag(column.GetFlag())
                && !assigned.clone().any(|name| name == column.Name.L)
        }) {
            let raw_utc = format_unix_timestamp(statement_timestamp, 6);
            let text = if column.GetType() == TypeDatetime {
                timestamp_from_storage(&raw_utc, *self.time_zone.borrow())?
            } else {
                raw_utc
            };
            let value = ParseTime(
                &StrictContext,
                &text,
                column.GetType(),
                column.GetDecimal().clamp(0, 6) as i32,
            )
            .map_err(|error| session_error("evaluate ON UPDATE CURRENT_TIMESTAMP", error))?;
            updated.insert(column.Name.L.clone(), Some(value.String()));
        }
        Ok(())
    }
}

fn virtual_timestamp_index(
    table: &astersql_meta_model::TableInfo,
    index: &astersql_meta_model::IndexInfo,
) -> bool {
    index.State == astersql_meta_model::StatePublic
        && !index.Primary
        && !index.Global
        && !index.Invisible
        && !index.HasCondition()
        && index.Columns.iter().all(|column| column.Length < 0)
        && index.Columns.iter().any(|column| {
            table
                .Columns
                .get(column.Offset as usize)
                .is_some_and(|column| {
                    column.IsGenerated()
                        && !column.GeneratedStored
                        && column.GetType() == TypeTimestamp
                })
        })
}

impl ConcreteSession {
    pub(super) fn relational_hinted_timestamp_index(
        &self,
        table: &astersql_meta_model::TableInfo,
        statement: &ast::SelectStmt,
        source: &ast::TableSource,
        read_committed: bool,
    ) -> Option<RelationalSecondaryIndexAccess> {
        if self.sql_dialect() != ast::SqlDialect::MySQL
            || read_committed
            || self.state.borrow().transaction.is_some()
            || table.GetPartitionInfo().is_some()
            || !source.Source.PartitionNames.is_empty()
            || !statement.OrderBy.is_empty()
            || !statement.GroupBy.is_empty()
            || !statement.WindowSpecs.is_empty()
            || statement.Having.is_some()
            || statement.lock_info.is_some()
            || !statement.From.as_ref().is_some_and(|from| {
                from.TableRefs.Right.is_none()
                    && matches!(
                        from.TableRefs.Left.as_deref(),
                        Some(ast::ResultSetNode::TableSource(_))
                    )
            })
        {
            return None;
        }
        let hints = source
            .Source
            .IndexHints
            .iter()
            .filter(|hint| hint.HintScope == ast::HintForScan);
        let index = table.Indices.iter().find(|index| {
            virtual_timestamp_index(table, index)
                && hints.clone().any(|hint| {
                    matches!(hint.HintType, ast::HintUse | ast::HintForce)
                        && hint.IndexNames.iter().any(|name| name.L == index.Name.L)
                })
                && !hints.clone().any(|hint| {
                    hint.HintType == ast::HintIgnore
                        && hint.IndexNames.iter().any(|name| name.L == index.Name.L)
                })
        })?;
        let covered_column = |name: &str| index.Columns.iter().any(|column| column.Name.L == name);
        let lossless_keys = index.Columns.iter().all(|column| {
            table
                .Columns
                .get(column.Offset as usize)
                .is_some_and(|column| {
                    column.GetType() == TypeTimestamp
                        || astersql_parser_mysql::util::IsIntegerType(column.GetType())
                })
        });
        let covering = lossless_keys
            && statement.Fields.Fields.iter().all(|field| {
                matches!(field.Expr.as_ref().map(|expr| &expr.Kind),
                Some(ast::ExprKind::Column(column)) if covered_column(&column.Name.L))
            })
            && statement.Where.as_ref().is_none_or(|predicate| {
                // Use the index row only if every residual predicate column is present.
                struct IndexedColumns<'a, F>(&'a F, bool);
                impl<F: Fn(&str) -> bool> ast::ExprNodeVisitor for IndexedColumns<'_, F> {
                    fn Enter(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
                        if let ast::ExprKind::Column(column) = &input.Kind {
                            self.1 &= (self.0)(&column.Name.L);
                        }
                        (input.clone(), !self.1)
                    }
                    fn Leave(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
                        (input.clone(), true)
                    }
                }
                let mut columns = IndexedColumns(
                    &covered_column,
                    !relational_expression_has_subquery(predicate),
                );
                let _ = predicate.Accept(&mut columns);
                columns.1
            });
        let (lower, upper) = astersql_tablecodec::GetTableIndexKeyRange(table.ID, index.ID);
        Some(RelationalSecondaryIndexAccess {
            covering,
            index: index.clone(),
            logical_ranges: Vec::new(),
            ranges: vec![(kv::Key(lower), kv::Key(upper), false)],
        })
    }

    pub(super) fn check_strict_timestamp_index_update(
        &self,
        table: &astersql_meta_model::TableInfo,
        mutations: &[(kv::Key, Option<Vec<u8>>)],
    ) -> SessionResult<()> {
        if self.state.borrow().txn_assertion_level != astersql_sessionctx_vardef::AssertionStrictStr
        {
            return Ok(());
        }
        let changed_indexes = mutations
            .iter()
            .filter(|(_, value)| value.is_none())
            .filter_map(|(key, _)| astersql_tablecodec::DecodeIndexID(key.clone()).ok())
            .filter(|index_id| {
                table.Indices.iter().any(|index| {
                    index.ID == *index_id && !index.Unique && virtual_timestamp_index(table, index)
                })
            })
            .collect::<HashSet<_>>();
        if changed_indexes.is_empty() {
            return Ok(());
        }
        for (key, value) in mutations.iter().filter(|(key, _)| {
            astersql_tablecodec::DecodeIndexID(key.clone())
                .is_ok_and(|id| changed_indexes.contains(&id))
        }) {
            let exists = self.read_raw_kv(key.clone())?.is_some();
            if value.is_none() && !exists {
                return Err(SessionError::new(
                    "assertion failed: old generated TIMESTAMP index entry is missing",
                ));
            }
            if value.is_some() && exists {
                return Err(SessionError::new(
                    "assertion failed: new generated TIMESTAMP index entry already exists",
                ));
            }
        }
        Ok(())
    }
}
