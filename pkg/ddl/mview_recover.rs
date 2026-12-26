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

use astersql_meta_model::TableInfo;
use astersql_parser_ast as ast;
use std::collections::HashSet;

/// The caller owns the DDL transaction. The reader is a separate session
/// pinned to snapshot_ts. All three tables contain only integers and NULL.
pub fn recover_schema_materialized_view_infos(
    tables: &[TableInfo],
    snapshot_ts: u64,
    mut read: impl FnMut(&str) -> Result<Vec<Vec<String>>, String>,
    mut write: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let views: Vec<_> = tables
        .iter()
        .filter(|t| t.MaterializedView.is_some())
        .map(|t| t.ID)
        .collect();
    let logs: Vec<_> = tables
        .iter()
        .filter(|t| t.MaterializedViewLog.is_some())
        .map(|t| t.ID)
        .collect();
    for (name, columns, ids) in [
        (
            "tidb_mview_refresh_info",
            "MVIEW_ID,LAST_SUCCESS_READ_TSO,LAST_SUCCESS_REFRESH_END_UNIX_SECONDS,NEXT_REFRESH_UNIX_SECONDS",
            &views,
        ),
        (
            "tidb_mlog_purge_info",
            "MLOG_ID,NEXT_PURGE_UNIX_SECONDS,LAST_PURGED_TSO",
            &logs,
        ),
        (
            "tidb_mview_fast_refresh_source_info",
            "MVIEW_ID,MLOG_ID",
            &views,
        ),
    ] {
        let key = columns.split(',').next().unwrap();
        let width = columns.split(',').count();
        for batch in ids.chunks(1000) {
            let list = batch
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let query = format!(
                "SELECT {columns} FROM mysql.{name} WHERE {key} IN ({list}) ORDER BY {key}"
            );
            let rows = read(&query).map_err(|e| {
                format!("flashback database: read mysql.{name} at TSO {snapshot_ts}: {e}")
            })?;
            let expected: HashSet<_> = batch.iter().copied().collect();
            let mut seen = HashSet::new();
            let mut tuples = Vec::new();
            for row in rows {
                let invalid =
                    || format!("flashback database: invalid maintenance row in mysql.{name}");
                if row.len() != width {
                    return Err(invalid());
                }
                let id = row[0].parse::<i64>().map_err(|_| invalid())?;
                if !expected.contains(&id) {
                    return Err(invalid());
                }
                seen.insert(id);
                let values = row
                    .iter()
                    .map(|v| {
                        if v.eq_ignore_ascii_case("null") || v == "<nil>" {
                            Ok("NULL".to_owned())
                        } else {
                            v.parse::<i128>()
                                .map(|i| i.to_string())
                                .map_err(|_| invalid())
                        }
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                tuples.push(format!("({})", values.join(",")));
            }
            if seen.len() != batch.len() {
                return Err(format!(
                    "[ddl:8204]flashback database: maintenance records missing from mysql.{name} at TSO {snapshot_ts}"
                ));
            }
            write(&format!(
                "INSERT INTO mysql.{name} ({columns}) VALUES {}",
                tuples.join(",")
            ))
            .map_err(|e| format!("flashback database: restore mysql.{name}: {e}"))?;
        }
    }
    Ok(())
}

// The Rust AST has no source spans for schema names. Parse with distinct
// candidate names and retain only offsets visited as schema qualifiers.
// Splicing those spans preserves canonical literals, charset introducers,
// optimizer hints and syntax for which restore_node falls back to raw text.
#[derive(Default)]
struct SchemaReferences(HashSet<String>);
impl ast::Visitor for SchemaReferences {
    fn enter(&mut self, _: &dyn ast::Node) -> bool {
        false
    }
    fn leave(&mut self, _: &dyn ast::Node) -> bool {
        true
    }
    fn enter_table_name(&mut self, t: &ast::TableName) -> bool {
        self.0.insert(t.Schema.L.clone());
        false
    }
    fn enter_column_name(&mut self, c: &ast::ColumnName) -> bool {
        self.0.insert(c.Schema.L.clone());
        false
    }
    fn enter_embedded(&mut self, node: &dyn std::any::Any) -> bool {
        if let Some(w) = node
            .downcast_ref::<ast::SelectField>()
            .and_then(|f| f.WildCard.as_ref())
        {
            self.0.insert(w.Schema.L.clone());
        }
        if let Some(h) = node.downcast_ref::<ast::TableOptimizerHint>() {
            self.0.extend(h.Tables.iter().map(|t| t.DBName.L.clone()));
        }
        false
    }
}

pub fn rewrite_recovered_view_schema(
    table: &mut TableInfo,
    old: &str,
    new: &str,
) -> Result<(), String> {
    if old.eq_ignore_ascii_case(new) {
        return Ok(());
    }
    if old.is_empty() {
        return Err("flashback database: missing source schema".into());
    }
    let mut parser = astersql_parser::New();
    let definition = if let Some(mv) = table.MaterializedView.as_mut() {
        let mut mode = mv.DefinitionSQLMode;
        mode.0 &= !astersql_parser_mysql::r#const::ModeNoBackslashEscapes.0;
        parser.SetSQLMode(mode);
        &mut mv.SQLContent
    } else if let Some(view) = table.View.as_mut() {
        &mut view.SelectStmt
    } else {
        return Ok(());
    };
    let parse_error = |e: String| {
        format!(
            "flashback database: parse definition of view {}: {e}",
            table.Name.O
        )
    };
    let original = parser
        .ParseOneStmt(definition, &table.Charset, &table.Collate)
        .map_err(|e| parse_error(e.to_string()))?;
    let mut refs = SchemaReferences::default();
    original.accept(&mut refs);
    if !refs.0.contains(&old.to_lowercase()) {
        return Ok(());
    }
    let lower = definition.to_ascii_lowercase();
    let mut prefix = "__fb_".to_owned();
    while lower.contains(&prefix) {
        prefix.push('_');
    }
    let mut spans = Vec::new();
    let mut marked = String::new();
    let mut last = 0;
    let needle = old.to_ascii_lowercase().replace('`', "``");
    for (offset, _) in lower.match_indices(needle.as_str()) {
        let end = offset + needle.len();
        let quote = offset
            .checked_sub(1)
            .map(|i| lower.as_bytes()[i])
            .filter(|c| matches!(*c, b'`' | b'"') && lower.as_bytes().get(end) == Some(c));
        let start = offset - usize::from(quote.is_some());
        let stop = end + usize::from(quote.is_some());
        if start < last || !lower[stop..].trim_start().starts_with('.') {
            continue;
        }
        let tag = format!("{prefix}{}", spans.len());
        marked.push_str(&definition[last..offset]);
        marked.push_str(&tag);
        last = end;
        spans.push((start, stop, tag));
    }
    marked.push_str(&definition[last..]);
    let stmt = parser
        .ParseOneStmt(&marked, &table.Charset, &table.Collate)
        .map_err(|e| parse_error(e.to_string()))?;
    let mut found = SchemaReferences::default();
    stmt.accept(&mut found);
    let quoted = format!("`{}`", new.replace('`', "``"));
    let mut output = definition.clone();
    for (start, end, tag) in spans.into_iter().rev() {
        if found.0.contains(&tag) {
            output.replace_range(start..end, &quoted);
        }
    }
    let rewritten = parser
        .ParseOneStmt(&output, &table.Charset, &table.Collate)
        .map_err(|e| parse_error(e.to_string()))?;
    let mut remaining = SchemaReferences::default();
    rewritten.accept(&mut remaining);
    if remaining.0.contains(&old.to_lowercase()) {
        return Err(format!(
            "flashback database: rewrite definition of view {}",
            table.Name.O
        ));
    }
    *definition = output;
    Ok(())
}
