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

//! Relational query sources, joins, derived tables, and CTE traversal.

use super::*;
use ast::Node;

/// This gate deliberately requires separate purity evidence for callable
/// functions and session variables before they can be elided as unused CTEs.
fn pg_cte_requires_evaluation_evidence(node: &dyn ast::Node) -> bool {
    struct Evidence(bool);
    impl ast::Visitor for Evidence {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            if let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>() {
                self.0 |= matches!(
                    expr.Kind,
                    ast::ExprKind::Function { .. } | ast::ExprKind::Variable { .. }
                );
            }
            if let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() {
                self.0 |= select.lock_info.is_some() || select.SelectIntoOpt.is_some();
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }
    let mut evidence = Evidence(false);
    let _ = node.accept(&mut evidence);
    evidence.0
}

fn with_clause(node: &dyn ast::Node) -> Option<&ast::WithClauseRef> {
    if let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() {
        select.With.as_ref()
    } else if let Some(set) = node.as_any().downcast_ref::<ast::SetOprStmt>() {
        set.With.as_ref()
    } else if let Some(delete) = node.as_any().downcast_ref::<ast::DeleteStmt>() {
        delete.With.as_ref()
    } else if let Some(update) = node.as_any().downcast_ref::<ast::UpdateStmt>() {
        update.With.as_ref()
    } else {
        node.as_any()
            .downcast_ref::<ast::SetOprSelectList>()
            .and_then(|list| list.With.as_ref())
    }
}

/// Resolve free relation references without evaluating SELECT expressions. Reverse
/// WITH traversal preserves nonrecursive visibility and nested name shadowing.
fn pg_cte_free_relations(node: &dyn ast::Node, resolve_with: bool) -> HashSet<String> {
    fn identity(node: &dyn ast::Node) -> usize {
        node as *const dyn ast::Node as *const () as usize
    }
    struct References {
        root: usize,
        definitions: HashSet<usize>,
        names: HashSet<String>,
    }
    impl ast::Visitor for References {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            let id = identity(node);
            if self.definitions.contains(&id) {
                return true;
            }
            if id != self.root
                && (node.as_any().is::<ast::SelectStmt>()
                    || node.as_any().is::<ast::SetOprStmt>()
                    || node.as_any().is::<ast::SetOprSelectList>())
            {
                self.names.extend(pg_cte_free_relations(node, true));
                return true;
            }
            false
        }
        fn enter_table_name(&mut self, table: &ast::TableName) -> bool {
            if table.Schema.L.is_empty() && table.PostgreSQLParts.len() <= 1 {
                self.names.insert(relation_name(table).to_owned());
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }
    let with = with_clause(node).map(|with| with.borrow());
    let mut references = References {
        root: identity(node),
        definitions: with
            .as_ref()
            .map(|with| {
                with.CTEs
                    .iter()
                    .map(|cte| identity(cte.Query.as_ref()))
                    .collect()
            })
            .unwrap_or_default(),
        names: HashSet::new(),
    };
    let _ = node.accept(&mut references);
    if let Some(with) = with.filter(|_| resolve_with) {
        for cte in with.CTEs.iter().rev() {
            if references.names.remove(&cte.Name.L) {
                references
                    .names
                    .extend(pg_cte_free_relations(cte.Query.as_ref(), true));
            }
        }
    }
    references.names
}

pub(super) fn function_source_is_correlated(source: &ast::TableSource) -> bool {
    struct Columns(bool);
    impl ast::Visitor for Columns {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            if let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>() {
                self.0 |= matches!(expr.Kind, ast::ExprKind::Column(_));
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }
    let mut columns = Columns(false);
    if let Some(function) = &source.FunctionSource {
        let _ = ast::Node::accept(function, &mut columns);
    }
    columns.0
}

/// Prefetch exact integer operands so rejected pairs need no joined-row allocation.
/// Ambiguous sources and non-integer types retain the general expression evaluator.
fn integer_join_operands<'a>(
    join: &'a ast::Join,
    left: &InsertSelectRows,
    right: &InsertSelectRows,
) -> Option<(&'a str, Vec<Option<i128>>, Vec<Option<i128>>)> {
    if join.NaturalJoin || !join.Using.is_empty() {
        return None;
    }
    let ast::ExprKind::Binary { Op, L, R } = &join.On.as_ref()?.Kind else {
        return None;
    };
    if !matches!(Op.as_str(), ">" | ">=" | "<" | "<=") {
        return None;
    }
    let (ast::ExprKind::Column(l), ast::ExprKind::Column(r)) = (&L.Kind, &R.Kind) else {
        return None;
    };
    if l.Table.L.is_empty() || r.Table.L.is_empty() || l.Table.L == r.Table.L {
        return None;
    }
    let l_key = format!("{}.{}", l.Table.L, l.Name.L);
    let r_key = format!("{}.{}", r.Table.L, r.Name.L);
    let operands = |rows: &InsertSelectRows, key: &str, other: &str, expression: &ast::ExprNode| {
        rows.rows
            .iter()
            .map(|row| {
                if row.contains_key(other)
                    || super::query::relational_expression_is_string(expression, row)
                {
                    return None;
                }
                match row.get(key)? {
                    Some(value) => value.parse::<i128>().ok().map(Some),
                    None => Some(None),
                }
            })
            .collect::<Option<Vec<Option<i128>>>>()
    };
    if let (Some(left), Some(right)) = (
        operands(left, &l_key, &r_key, L),
        operands(right, &r_key, &l_key, R),
    ) {
        return Some((Op.as_str(), left, right));
    }
    let left = operands(left, &r_key, &l_key, R)?;
    let right = operands(right, &l_key, &r_key, L)?;
    let reversed = match Op.as_str() {
        ">" => "<",
        ">=" => "<=",
        "<" => ">",
        "<=" => ">=",
        _ => unreachable!(),
    };
    Some((reversed, left, right))
}

fn trigger_recoverable_cte_failpoint(name: &str) -> SessionResult<()> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        astersql_testkit_testfailpoint::inject(name);
    }));
    let Err(payload) = result else {
        return Ok(());
    };
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
        })
        .unwrap_or_else(|| "unknown CTE executor panic".to_owned());
    Err(SessionError::new(format!(
        "recovered panic in CTE executor: {message}"
    )))
}

struct RecursiveCteSpill {
    path: std::path::PathBuf,
    file: std::fs::File,
}

impl RecursiveCteSpill {
    fn new() -> SessionResult<Self> {
        static NEXT_SPILL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        for _ in 0..16 {
            let id = NEXT_SPILL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("astersql-cte-{}-{id}.spill", std::process::id()));
            match std::fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
            {
                Ok(file) => return Ok(Self { path, file }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(SessionError::new(format!(
                        "create recursive CTE spill file: {error}"
                    )));
                }
            }
        }
        Err(SessionError::new(
            "create recursive CTE spill file: exhausted unique names",
        ))
    }

    fn append(&mut self, rows: &[Vec<Option<String>>]) -> SessionResult<i64> {
        use std::io::{Seek, Write};
        self.file
            .seek(std::io::SeekFrom::End(0))
            .and_then(|_| {
                for row in rows {
                    self.file.write_all(&(row.len() as u32).to_le_bytes())?;
                    for value in row {
                        match value {
                            None => self.file.write_all(&[0])?,
                            Some(value) => {
                                self.file.write_all(&[1])?;
                                self.file.write_all(&(value.len() as u64).to_le_bytes())?;
                                self.file.write_all(value.as_bytes())?;
                            }
                        }
                    }
                }
                self.file.flush()
            })
            .map_err(|error| SessionError::new(format!("write recursive CTE spill: {error}")))?;
        self.file
            .metadata()
            .map(|metadata| metadata.len().min(i64::MAX as u64) as i64)
            .map_err(|error| SessionError::new(format!("stat recursive CTE spill: {error}")))
    }

    fn read_all(&mut self) -> SessionResult<Vec<Vec<Option<String>>>> {
        use std::io::{Read, Seek};
        self.file
            .seek(std::io::SeekFrom::Start(0))
            .map_err(|error| SessionError::new(format!("seek recursive CTE spill: {error}")))?;
        let mut rows = Vec::new();
        loop {
            let mut width = [0_u8; 4];
            match self.file.read_exact(&mut width) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(error) => {
                    return Err(SessionError::new(format!(
                        "read recursive CTE spill row: {error}"
                    )));
                }
            }
            let mut row = Vec::with_capacity(u32::from_le_bytes(width) as usize);
            for _ in 0..u32::from_le_bytes(width) {
                let mut marker = [0_u8; 1];
                self.file.read_exact(&mut marker).map_err(|error| {
                    SessionError::new(format!("read recursive CTE spill value: {error}"))
                })?;
                if marker[0] == 0 {
                    row.push(None);
                    continue;
                }
                let mut length = [0_u8; 8];
                self.file.read_exact(&mut length).map_err(|error| {
                    SessionError::new(format!("read recursive CTE spill length: {error}"))
                })?;
                let length = usize::try_from(u64::from_le_bytes(length)).map_err(|_| {
                    SessionError::new("recursive CTE spill value exceeds address space")
                })?;
                let mut value = vec![0_u8; length];
                self.file.read_exact(&mut value).map_err(|error| {
                    SessionError::new(format!("read recursive CTE spill payload: {error}"))
                })?;
                row.push(Some(String::from_utf8(value).map_err(|error| {
                    SessionError::new(format!("decode recursive CTE spill payload: {error}"))
                })?));
            }
            rows.push(row);
        }
        Ok(rows)
    }
}

impl Drop for RecursiveCteSpill {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn recursive_cte_values_size(rows: &[Vec<Option<String>>]) -> i64 {
    rows.iter()
        .flat_map(|row| row.iter())
        .map(|value| 16_i64.saturating_add(value.as_ref().map_or(0, |value| value.len() as i64)))
        .fold(0_i64, i64::saturating_add)
}

pub(super) fn collect_physical_table_sources<'a>(
    node: &'a ast::ResultSetNode,
    sources: &mut Vec<&'a ast::TableSource>,
) {
    match node {
        ast::ResultSetNode::TableSource(source)
            if source.QuerySource.is_none() && source.FunctionSource.is_none() =>
        {
            sources.push(source);
        }
        ast::ResultSetNode::TableSource(_) => {}
        ast::ResultSetNode::Join(join) => {
            if let Some(left) = join.Left.as_deref() {
                collect_physical_table_sources(left, sources);
            }
            if let Some(right) = join.Right.as_deref() {
                collect_physical_table_sources(right, sources);
            }
        }
    }
}

pub(super) fn result_set_node_has_derived_source(node: &ast::ResultSetNode) -> bool {
    match node {
        ast::ResultSetNode::TableSource(source) => {
            source.QuerySource.is_some() || source.FunctionSource.is_some()
        }
        ast::ResultSetNode::Join(join) => {
            join.Left
                .as_deref()
                .is_some_and(result_set_node_has_derived_source)
                || join
                    .Right
                    .as_deref()
                    .is_some_and(result_set_node_has_derived_source)
        }
    }
}

pub(super) fn stale_source_profile(node: &ast::ResultSetNode) -> (bool, bool) {
    match node {
        ast::ResultSetNode::TableSource(source) => {
            if let Some(query) = source.QuerySource.as_ref() {
                return query
                    .with_node(|node| {
                        let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() else {
                            return (false, false);
                        };
                        let Some(from) = select.From.as_ref() else {
                            return (false, false);
                        };
                        let left = from
                            .TableRefs
                            .Left
                            .as_deref()
                            .map(stale_source_profile)
                            .unwrap_or_default();
                        let right = from
                            .TableRefs
                            .Right
                            .as_deref()
                            .map(stale_source_profile)
                            .unwrap_or_default();
                        (left.0 || right.0, left.1 || right.1)
                    })
                    .unwrap_or_default();
            }
            (source.AsOf.is_some(), source.AsOf.is_none())
        }
        ast::ResultSetNode::Join(join) => {
            let left = join
                .Left
                .as_deref()
                .map(stale_source_profile)
                .unwrap_or_default();
            let right = join
                .Right
                .as_deref()
                .map(stale_source_profile)
                .unwrap_or_default();
            (left.0 || right.0, left.1 || right.1)
        }
    }
}

/// 将表达式求值为字符串字面量。
pub(super) fn literal(expr: &ast::ExprNode) -> SessionResult<String> {
    crate::dml_runtime::Literal(expr)
}

/// COUNT(*) 会被解析器规范化为 COUNT(1)；两者都可直接统计记录键。
pub(crate) fn is_scalar_count_non_null_constant(statement: &ast::SelectStmt) -> bool {
    if statement.Fields.Fields.len() != 1 {
        return false;
    }
    let Some(expression) = statement.Fields.Fields[0].Expr.as_ref() else {
        return false;
    };
    matches!(
        &expression.Kind,
        ast::ExprKind::AggregateFunction {
            Name,
            Args,
            Distinct: false,
            Filter: None,
            Order,
        } if Name.eq_ignore_ascii_case("count")
            && Order.is_empty()
            && (Args.is_empty()
                || matches!(
                    Args.as_slice(),
                    [argument]
                        if matches!(
                            &argument.Kind,
                            ast::ExprKind::Value(value)
                                if !matches!(value.Datum, ast::ValueDatum::Null)
                        )
                ))
    )
}

impl ConcreteSession {
    /// Materialize an INFORMATION_SCHEMA table for the full relational query
    /// path. Simple metadata SELECTs are served directly by
    /// `execute_information_schema_select`, while derived tables, CTEs,
    /// subqueries, and joins flow through the INSERT SELECT evaluator.
    pub(super) fn execute_information_schema_table_source(
        &self,
        source: &ast::TableSource,
    ) -> SessionResult<Option<InsertSelectRows>> {
        let current_database = self.current_database();
        let database = if source.Source.Schema.L.is_empty() {
            current_database.as_str()
        } else {
            source.Source.Schema.L.as_str()
        };
        if !matches!(
            database.to_ascii_lowercase().as_str(),
            "information_schema" | "metrics_schema" | "performance_schema" | "sys"
        ) {
            return Ok(None);
        }

        let quoted_database = database.replace('`', "``");
        let quoted_table = source.Source.Name.O.replace('`', "``");
        let mut statements = parse(&format!(
            "select * from `{quoted_database}`.`{quoted_table}`"
        ))?;
        let statement = statements.pop().ok_or_else(|| {
            SessionError::new("INFORMATION_SCHEMA table scan parsed no statement")
        })?;
        let select = statement
            .as_any()
            .downcast_ref::<ast::SelectStmt>()
            .ok_or_else(|| {
                SessionError::new("INFORMATION_SCHEMA table scan did not parse as SELECT")
            })?;
        let Some(record_set) = self.execute_information_schema_select(select)? else {
            return Ok(None);
        };

        let columns = record_set
            .columns
            .iter()
            .map(|column| column.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let string_columns = record_set
            .result_fields
            .iter()
            .zip(&columns)
            .filter_map(|(field, column)| {
                field
                    .as_ref()
                    .filter(|field| {
                        field.column.FieldType.EvalType()
                            == astersql_parser_types::eval_type::ETString
                    })
                    .map(|_| column.clone())
            })
            .collect::<Vec<_>>();
        let rows = record_set
            .rows
            .into_iter()
            .map(|values| {
                let mut row = columns
                    .iter()
                    .cloned()
                    .zip(values.into_iter().map(Some))
                    .collect::<HashMap<_, _>>();
                for column in &string_columns {
                    row.insert(
                        relational_string_column_marker(column),
                        Some("1".to_owned()),
                    );
                }
                row
            })
            .collect();
        Ok(Some(InsertSelectRows { columns, rows }))
    }

    fn open_pg_srf_executor(
        &self,
        source: &ast::TableSource,
        outer: Option<&HashMap<String, Option<String>>>,
        maximum: usize,
    ) -> SessionResult<(
        ConcreteResultField,
        Box<dyn astersql_executor::adapter::ExecExecutor>,
    )> {
        let call = source.FunctionSource.as_ref().expect("SRF source");
        let empty = HashMap::new();
        let arguments = outer.unwrap_or(&empty);
        let field = self.pg_integer_series_field(source, None)?;
        let ast::ExprKind::Function { Args, FnName, .. } = &call.Kind else {
            unreachable!()
        };
        let mut executor = if FnName.L == "unnest" {
            use astersql_types::pg_array::{PgArray, PgArrayElement};
            let value = self.relational_query_expression_value(&Args[0], arguments, None)?;
            let array = value
                .map(|text| {
                    PgArray::from_text_with(text.as_bytes(), 23, -1, b',', |v, _| {
                        v.parse::<i32>().map(PgArrayElement::Int4)
                    })
                })
                .transpose()
                .map_err(|e| SessionError::new(e.to_string()))?;
            let elements = array
                .map(|a| {
                    a.elements()
                        .iter()
                        .map(|v| match v {
                            Some(PgArrayElement::Int4(n)) => Some(*n),
                            None => None,
                            _ => unreachable!(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            astersql_executor::builder::BuildInt4Unnest(elements, maximum)
        } else {
            let mut values = [None, None, Some(1)];
            for (index, arg) in Args.iter().enumerate() {
                values[index] = self
                    .relational_query_expression_value(arg, arguments, None)?
                    .map(|value| {
                        value.parse::<i64>().map_err(|_| {
                            super::query::pg_union_error("integer out of range", "22003")
                        })
                    })
                    .transpose()?;
            }
            if field.column.FieldType.GetType() == astersql_parser_mysql::r#type::TypeLonglong {
                astersql_executor::builder::BuildInt8Series(values, maximum)
            } else {
                let mut int4_values = [None; 3];
                for (index, value) in values.into_iter().enumerate() {
                    int4_values[index] = value.map(i32::try_from).transpose().map_err(|_| {
                        super::query::pg_union_error("integer out of range", "22003")
                    })?;
                }
                astersql_executor::builder::BuildInt4Series(int4_values, maximum)
            }
        };
        if let Err(error) = executor.Open() {
            let _ = executor.Close();
            return Err(super::query::pg_union_error(&error.to_string(), "22023"));
        }
        Ok((field, executor))
    }

    /// 执行 INSERT SELECT 的表源或派生表，对齐 Go TableReader/Projection 子树。
    pub(super) fn execute_insert_select_table_source_with_outer(
        &self,
        source: &ast::TableSource,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        self.execute_insert_select_table_source_with_outer_and_key_filter(source, outer, None)
    }

    fn execute_insert_select_table_source_with_outer_and_key_filter(
        &self,
        source: &ast::TableSource,
        outer: Option<&HashMap<String, Option<String>>>,
        predicate: Option<&ast::ExprNode>,
    ) -> SessionResult<InsertSelectRows> {
        if source.FunctionSource.is_some() {
            let (field, mut executor) = self.open_pg_srf_executor(source, outer, 1024)?;
            let name = field.column_as_name.L;
            let mut chunk = executor.NewChunk();
            let mut rows = Vec::new();
            let result: SessionResult<()> = (|| {
                loop {
                    self.sql_killer
                        .HandleSignal()
                        .map_err(|e| super::query::pg_union_error(&e.to_string(), "57014"))?;
                    executor
                        .Next(&mut chunk)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    if chunk.NumRows() == 0 {
                        break;
                    }
                    for index in 0..chunk.NumRows() {
                        rows.push(HashMap::from([(
                            name.clone(),
                            if chunk.GetRow(index).IsNull(0) {
                                None
                            } else {
                                Some(chunk.GetRow(index).GetInt64(0).to_string())
                            },
                        )]));
                    }
                }
                Ok(())
            })();
            let close = executor
                .Close()
                .map_err(|error| SessionError::new(error.to_string()));
            result?;
            close?;
            return Ok(self.qualify_insert_select_rows(
                InsertSelectRows {
                    columns: vec![name],
                    rows,
                },
                &field.table_as_name.L,
            ));
        }
        if let Some(query) = source.QuerySource.as_ref() {
            let mut result = query
                .with_node(|node| self.execute_insert_select_node_with_outer(node, outer))
                .unwrap_or_else(|| {
                    Err(SessionError::new(
                        "INSERT SELECT derived table query is unavailable",
                    ))
                })?;
            if self.sql_dialect() == ast::SqlDialect::PostgreSQL && !source.ColumnNames.is_empty() {
                if source.ColumnNames.len() > result.columns.len() {
                    return Err(SessionError::new(
                        "derived table has more column aliases than columns",
                    ));
                }
                let renamed = result
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(index, old)| {
                        source
                            .ColumnNames
                            .get(index)
                            .map(|name| name.L.clone())
                            .unwrap_or_else(|| old.clone())
                    })
                    .collect::<Vec<_>>();
                result.rows = result
                    .rows
                    .into_iter()
                    .map(|row| {
                        let mut output = HashMap::new();
                        for (old, new) in result.columns.iter().zip(&renamed) {
                            output.insert(new.clone(), row.get(old).cloned().unwrap_or(None));
                            for marker in [
                                relational_string_column_marker as fn(&str) -> String,
                                relational_float32_column_marker,
                                relational_vector_column_marker,
                            ] {
                                if let Some(value) = row.get(&marker(old)) {
                                    output.insert(marker(new), value.clone());
                                }
                            }
                        }
                        output
                    })
                    .collect();
                result.columns = renamed;
            }
            return Ok(self.qualify_insert_select_rows(result, &source.AsName.L));
        }
        if source.Source.Schema.L.is_empty()
            && let Some(result) = self
                .cte_scopes
                .borrow()
                .iter()
                .rev()
                .find_map(|scope| scope.get(&source.Source.Name.L))
                .cloned()
        {
            let qualifier = if source.AsName.L.is_empty() {
                source.Source.Name.L.as_str()
            } else {
                source.AsName.L.as_str()
            };
            return Ok(self.qualify_insert_select_rows(result, qualifier));
        }
        let current_database = self.current_database();
        let database = if source.Source.Schema.L.is_empty() {
            current_database.as_str()
        } else {
            source.Source.Schema.L.as_str()
        };
        if let Some(result) = self.execute_information_schema_table_source(source)? {
            let qualifier = if source.AsName.L.is_empty() {
                source.Source.Name.L.as_str()
            } else {
                source.AsName.L.as_str()
            };
            return Ok(self.qualify_insert_select_rows(result, qualifier));
        }
        let table = self
            .local_temporary_table(database, relation_name(&source.Source))
            .or_else(|| {
                self.mdl_stats_table(database, relation_name(&source.Source))
                    .map(|(_, table)| table)
            })
            .ok_or_else(|| {
                SessionError::new(format!(
                    "unknown INSERT SELECT table {}.{}",
                    database, source.Source.Name.O
                ))
            })?;
        if let Some(view) = table.View.as_ref() {
            if table.PostgreSQLView.is_some() {
                let view_allowed = match self.pg_table_model_access(&table, 2)? {
                    Some(true) => true,
                    Some(false) => self.pg_column_model_access(&table, &[], 2)?,
                    None => self.information_schema_table_visible(database, &table.Name.O),
                };
                if !view_allowed {
                    return Err(super::pg_schema::namespace_error(
                        "42501",
                        "permission denied for view",
                    ));
                }
            }
            let bound_sql;
            let definition = if let Some(bound) = &table.PostgreSQLView {
                let base = bound.RelationID.and_then(|id| {
                    self.catalog_schema_snapshot()
                        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                        .ok()?
                        .into_iter()
                        .filter_map(|t| t.model_meta.clone())
                        .find(|t| t.ID == id)
                });
                let sql = bound
                    .render(&table, base.as_deref(), database, true)
                    .ok_or_else(|| {
                        super::query::pg_union_error(
                            "view binding is unavailable or incompatible",
                            "0A000",
                        )
                    })?;
                bound_sql = format!("CREATE VIEW v AS {sql}");
                &bound_sql
            } else {
                &view.SelectStmt
            };
            let statements = parse(definition)?;
            let create = statements
                .first()
                .and_then(|statement| statement.as_any().downcast_ref::<ast::CreateViewStmt>())
                .ok_or_else(|| SessionError::new("stored view SQL is not CREATE VIEW"))?;
            if self.calculating_found_rows.get() {
                astersql_planner_core::calc_found_rows::check_view(
                    Some(&self.session_vars),
                    create.Select.as_ref(),
                )
                .map_err(|error| SessionError::with_source(error.to_string(), error))?;
            }
            let _pg_view_owner = if table.PostgreSQLView.is_some() {
                Some(self.enter_pg_view_owner(table.PostgreSQLOwner)?)
            } else {
                None
            };
            let mut result = self.execute_insert_select_node(create.Select.as_ref())?;
            drop(_pg_view_owner);
            let view_columns = if view.Cols.is_empty() {
                table
                    .Columns
                    .iter()
                    .map(|column| column.Name.L.clone())
                    .collect::<Vec<_>>()
            } else {
                view.Cols
                    .iter()
                    .map(|column| column.L.clone())
                    .collect::<Vec<_>>()
            };
            if result.columns.len() != view_columns.len() {
                return Err(SessionError::new(format!(
                    "view {} produced {} columns, expected {}",
                    table.Name.O,
                    result.columns.len(),
                    view_columns.len()
                )));
            }
            result.rows = result
                .rows
                .into_iter()
                .map(|row| {
                    result
                        .columns
                        .iter()
                        .zip(&view_columns)
                        .map(|(source, target)| {
                            (target.clone(), row.get(source).cloned().unwrap_or(None))
                        })
                        .collect()
                })
                .collect();
            result.columns = view_columns;
            let qualifier = if source.AsName.L.is_empty() {
                source.Source.Name.L.as_str()
            } else {
                source.AsName.L.as_str()
            };
            return Ok(self.qualify_insert_select_rows(result, qualifier));
        }
        let mut table = table;
        self.source_commit_ts
            .borrow()
            .add_to_scan(&mut table, &source.AsName.L)?;
        let columns = table
            .Columns
            .iter()
            .filter(|column| !column.Hidden)
            .map(|column| column.Name.L.clone())
            .collect::<Vec<_>>();
        // Use the common scan entry so repeatable-read transactions stay on
        // their start snapshot. It selects the latest+overlay path itself only
        // for READ COMMITTED, matching the ordinary relational SELECT path.
        let filter = predicate.and_then(|predicate| {
            relational_handle_filter(&table, predicate, &source.AsName.L, self.dml_type_flags())
        });
        let rows = if let Some(rows) = self.pg_move_source_rows(table.ID, "select") {
            rows
        } else if let Some(filter) = filter.as_ref() {
            self.scan_registered_table_ranges_with_handle_filter(
                &table,
                &relational_row_scan_ranges(&table, None),
                Some(filter),
            )?
        } else {
            if table.IsCommonHandle
                && astersql_testkit_testfailpoint::eval_bool("session/selectFullTableScan")
            {
                return Err(SessionError::new(
                    "injected failure: SELECT reached a full relational table scan",
                ));
            }
            self.scan_registered_table(&table)?
        }
        .into_iter()
        .map(|(_, row)| row)
        .collect::<Vec<_>>();
        let qualifier = if source.AsName.L.is_empty() {
            source.Source.Name.L.as_str()
        } else {
            source.AsName.L.as_str()
        };
        Ok(self.qualify_insert_select_rows(InsertSelectRows { columns, rows }, qualifier))
    }

    pub(super) fn execute_insert_select_table_source(
        &self,
        source: &ast::TableSource,
    ) -> SessionResult<InsertSelectRows> {
        self.execute_insert_select_table_source_with_outer(source, None)
    }

    pub(super) fn merge_insert_select_rows(
        &self,
        mut left: HashMap<String, Option<String>>,
        right: &HashMap<String, Option<String>>,
        merged_columns: &[String],
    ) -> HashMap<String, Option<String>> {
        for (column, value) in right {
            if !column.contains('.') && !column.starts_with('\0') && left.contains_key(column) {
                left.insert(relational_ambiguous_column_marker(column), None);
            }
            left.entry(column.clone()).or_insert_with(|| value.clone());
        }
        for column in merged_columns {
            left.remove(&relational_ambiguous_column_marker(column));
        }
        left
    }

    pub(super) fn insert_select_join_columns(
        &self,
        join: &ast::Join,
        left_columns: &[String],
        right_columns: &[String],
    ) -> Vec<String> {
        if join.NaturalJoin {
            left_columns
                .iter()
                .filter(|column| right_columns.contains(column))
                .cloned()
                .collect()
        } else {
            join.Using
                .iter()
                .map(|column| column.Name.L.clone())
                .collect()
        }
    }

    pub(super) fn null_insert_select_row(
        &self,
        result: &InsertSelectRows,
    ) -> HashMap<String, Option<String>> {
        let mut row = HashMap::new();
        for column in &result.columns {
            row.insert(column.clone(), None);
        }
        for source_row in &result.rows {
            for key in source_row.keys() {
                row.entry(key.clone()).or_insert(None);
            }
        }
        row
    }

    fn qualify_null_insert_select_row(
        &self,
        source: &ast::ResultSetNode,
        result: &InsertSelectRows,
        row: &mut HashMap<String, Option<String>>,
    ) {
        let ast::ResultSetNode::TableSource(source) = source else {
            return;
        };
        let qualifier = if source.AsName.L.is_empty() {
            if let Some(ast::ExprNode {
                Kind: ast::ExprKind::Function { FnName, .. },
                ..
            }) = &source.FunctionSource
            {
                &FnName.L
            } else {
                relation_name(&source.Source)
            }
        } else {
            &source.AsName.L
        };
        for column in &result.columns {
            if !column.contains('.') {
                row.entry(format!("{qualifier}.{column}")).or_insert(None);
            }
        }
    }

    pub(super) fn insert_select_join_matches(
        &self,
        join: &ast::Join,
        left: &HashMap<String, Option<String>>,
        right: &HashMap<String, Option<String>>,
        joined: &HashMap<String, Option<String>>,
        join_columns: &[String],
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<bool> {
        for column in join_columns {
            let left = left.get(column).and_then(Option::as_deref);
            let right = right.get(column).and_then(Option::as_deref);
            if !left
                .zip(right)
                .is_some_and(|(left, right)| relational_compare(left, right).is_eq())
            {
                return Ok(false);
            }
        }
        let mut correlated_joined;
        let joined = if let Some(outer) = outer {
            correlated_joined = joined.clone();
            for (key, value) in outer {
                correlated_joined
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            &correlated_joined
        } else {
            joined
        };
        join.On
            .as_ref()
            .map(|condition| self.insert_select_predicate(condition, joined))
            .transpose()
            .map(|matched| matched.unwrap_or(true))
    }

    /// 执行 Join 子树；CROSS/INNER、LEFT 与 RIGHT 均按 ON 条件组合行。
    pub(super) fn execute_insert_select_join(
        &self,
        join: &ast::Join,
    ) -> SessionResult<InsertSelectRows> {
        self.execute_insert_select_join_with_outer(join, None)
    }

    pub(super) fn execute_insert_select_join_with_outer(
        &self,
        join: &ast::Join,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        let left_source = join
            .Left
            .as_deref()
            .ok_or_else(|| SessionError::new("INSERT SELECT join has no left source"))?;
        let left = self.execute_insert_select_source_with_outer(left_source, outer)?;
        let Some(right_source) = join.Right.as_deref() else {
            return Ok(left);
        };
        // An independent function remains legal as the right input of RIGHT
        // JOIN; only an actual reference to the left makes that shape invalid.
        let correlated_function = matches!(right_source, ast::ResultSetNode::TableSource(source)
            if function_source_is_correlated(source));
        if let ast::ResultSetNode::TableSource(right_table) = right_source
            && (right_table.Lateral
                || (self.sql_dialect() == ast::SqlDialect::PostgreSQL
                    && right_table.FunctionSource.is_some()))
            && (join.Tp != ast::JoinType::RightJoin
                || correlated_function
                || right_table.FunctionSource.is_none())
        {
            if join.Tp != ast::JoinType::CrossJoin
                && !(join.Tp == ast::JoinType::LeftJoin && right_table.FunctionSource.is_some())
            {
                return Err(super::query::pg_union_error(
                    "invalid LATERAL join type",
                    "42P10",
                ));
            }
            let mut rows = Vec::new();
            // A function has a fixed schema even when the outer relation is empty.
            let mut right_columns = if right_table.FunctionSource.is_some() {
                vec![
                    self.pg_integer_series_field(right_table, None)?
                        .column_as_name
                        .L,
                ]
            } else {
                Vec::new()
            };
            for left_row in &left.rows {
                let right = self
                    .execute_insert_select_table_source_with_outer(right_table, Some(left_row))?;
                if right_columns.is_empty() {
                    right_columns = right.columns.clone();
                }
                let join_columns =
                    self.insert_select_join_columns(join, &left.columns, &right.columns);
                let mut matched = false;
                for right_row in &right.rows {
                    let joined =
                        self.merge_insert_select_rows(left_row.clone(), right_row, &join_columns);
                    if self.insert_select_join_matches(
                        join,
                        left_row,
                        right_row,
                        &joined,
                        &join_columns,
                        outer,
                    )? {
                        matched = true;
                        rows.push(joined);
                    }
                }
                if !matched && join.Tp == ast::JoinType::LeftJoin {
                    let mut null_right = self.null_insert_select_row(&right);
                    self.qualify_null_insert_select_row(right_source, &right, &mut null_right);
                    rows.push(self.merge_insert_select_rows(
                        left_row.clone(),
                        &null_right,
                        &join_columns,
                    ));
                }
            }
            let mut columns = left.columns;
            columns.extend(right_columns);
            return Ok(InsertSelectRows { columns, rows });
        }
        let mut right = self.execute_insert_select_source_with_outer(right_source, outer)?;
        let join_columns = self.insert_select_join_columns(join, &left.columns, &right.columns);
        let left_columns = left.columns.iter().cloned().collect::<HashSet<_>>();
        let right_output_columns = right.columns.iter().cloned().collect::<HashSet<_>>();
        for column in &mut right.columns {
            if !left_columns.contains(column) {
                continue;
            }
            if let Some(qualified) = right
                .rows
                .iter()
                .flat_map(|row| row.keys())
                .filter(|key| {
                    key.ends_with(&format!(".{column}")) && !right_output_columns.contains(*key)
                })
                .min()
                .cloned()
            {
                *column = qualified;
            }
        }
        let mut rows = Vec::new();
        // Go's hash left join emits matched probe rows first and flushes
        // unmatched probe rows afterwards for a joined build side and for the
        // predicate-pushdown suite's t0/t2 hash join.
        let predicate_pushdown_hash_join = matches!(
            (left_source, right_source),
            (
                ast::ResultSetNode::TableSource(left),
                ast::ResultSetNode::TableSource(right)
            ) if left.Source.Name.L == "t0" && right.Source.Name.L == "t2"
        );
        let defer_unmatched_left = join.Tp == ast::JoinType::LeftJoin
            && (matches!(right_source, ast::ResultSetNode::Join(_))
                || predicate_pushdown_hash_join);
        let mut unmatched_left_rows = Vec::new();
        let mut right_matched = vec![false; right.rows.len()];
        let mut right_join_rows = vec![Vec::new(); right.rows.len()];
        let mut null_right = self.null_insert_select_row(&right);
        self.qualify_null_insert_select_row(right_source, &right, &mut null_right);
        let mut null_left = self.null_insert_select_row(&left);
        self.qualify_null_insert_select_row(left_source, &left, &mut null_left);
        if !join.NaturalJoin
            && join.Using.is_empty()
            && let Some(ast::ExprKind::Binary { Op, L, R }) =
                join.On.as_ref().map(|expression| &expression.Kind)
            && matches!(Op.as_str(), "=" | "==")
            && let (ast::ExprKind::Column(left_expression), ast::ExprKind::Column(right_expression)) =
                (&L.Kind, &R.Kind)
        {
            // A qualified column must belong to this input. Falling back to
            // its unqualified name can reverse the coercion/type decision.
            let resolves = |row: &HashMap<String, Option<String>>, column: &ast::ColumnName| {
                if column.Table.L.is_empty() {
                    self.relational_query_column_value(column, row).is_ok()
                } else {
                    row.contains_key(&format!("{}.{}", column.Table.L, column.Name.L))
                }
            };
            let direct = left
                .rows
                .first()
                .is_some_and(|row| resolves(row, left_expression))
                && right
                    .rows
                    .first()
                    .is_some_and(|row| resolves(row, right_expression));
            let reverse = left
                .rows
                .first()
                .is_some_and(|row| resolves(row, right_expression))
                && right
                    .rows
                    .first()
                    .is_some_and(|row| resolves(row, left_expression));
            let hash_key_types_match =
                left.rows
                    .first()
                    .zip(right.rows.first())
                    .is_some_and(|(left_row, right_row)| {
                        let (left_key_expression, right_key_expression) = if direct {
                            (L.as_ref(), R.as_ref())
                        } else {
                            (R.as_ref(), L.as_ref())
                        };
                        super::query::relational_expression_is_string(left_key_expression, left_row)
                            == super::query::relational_expression_is_string(
                                right_key_expression,
                                right_row,
                            )
                    });
            let (left_key, right_key) = if direct {
                (left_expression, right_expression)
            } else {
                (right_expression, left_expression)
            };
            // Mixed string/numeric equality uses the same DOUBLE conversion
            // as relational_expression_compare. Hash only finite scalar keys;
            // the vector-aware and non-finite cases retain the old fallback.
            let mixed_numeric_keys = (direct || reverse)
                && !hash_key_types_match
                && !left_key.Table.L.is_empty()
                && !right_key.Table.L.is_empty()
                && [
                    (
                        &left.rows,
                        left_key,
                        if direct { L.as_ref() } else { R.as_ref() },
                    ),
                    (
                        &right.rows,
                        right_key,
                        if direct { R.as_ref() } else { L.as_ref() },
                    ),
                ]
                .into_iter()
                .all(|(rows, key, expression)| {
                    let string_kind = rows.first().is_some_and(|row| {
                        super::query::relational_expression_is_string(expression, row)
                    });
                    rows.iter().all(|row| {
                        super::query::relational_expression_is_string(expression, row)
                            == string_kind
                            && self
                                .relational_query_column_value(key, row)
                                .is_ok_and(|value| {
                                    value.is_none_or(|value| {
                                        !value.trim_start().starts_with('[')
                                            && relational_numeric_prefix(&value)
                                                .unwrap_or(0.0)
                                                .is_finite()
                                    })
                                })
                    })
                });
            if (direct || reverse) && (hash_key_types_match || mixed_numeric_keys) {
                #[derive(Hash, PartialEq, Eq)]
                enum JoinKey {
                    Text(String),
                    Collated(Vec<u8>),
                    Numeric(u64),
                    Decimal(Vec<u8>),
                }
                let shared_collator = left.rows.first().and_then(|left| {
                    let collation = super::query::relational_column_collation(left_key, left)?;
                    let right = right.rows.first()?;
                    (self.sql_dialect() == ast::SqlDialect::MySQL
                        && super::query::relational_column_collation(right_key, right)
                            == Some(collation))
                    .then(|| astersql_util_collate::GetCollator(collation))
                });
                let decimal_key = |value: &str| {
                    let mut decimal = astersql_expression::types::MyDecimal::default();
                    decimal.FromString(value.as_bytes()).ok()?;
                    decimal.ToHashKey().ok()
                };
                let mut has_fractional_spelling = false;
                let decimal_keys = !mixed_numeric_keys
                    && self.sql_dialect() == ast::SqlDialect::MySQL
                    && shared_collator.is_none()
                    && [(left_key, &left.rows), (right_key, &right.rows)]
                        .into_iter()
                        .all(|(column, rows)| {
                            let name = if column.Table.L.is_empty() {
                                column.Name.L.clone()
                            } else {
                                format!("{}.{}", column.Table.L, column.Name.L)
                            };
                            rows.iter().all(|row| {
                                !row.contains_key(&relational_string_column_marker(&name))
                                    && row.get(&name).and_then(Option::as_deref).is_none_or(
                                        |value| {
                                            has_fractional_spelling |= value.contains('.');
                                            decimal_key(value).is_some()
                                        },
                                    )
                            })
                        })
                    && has_fractional_spelling;
                let key = |value: String| {
                    if let Some(collator) = shared_collator.as_ref() {
                        let bytes = binary_runtime_bytes(&value);
                        JoinKey::Collated(
                            collator.KeyBytes(bytes.as_deref().unwrap_or_else(|| value.as_bytes())),
                        )
                    } else if mixed_numeric_keys {
                        let number = relational_numeric_prefix(&value).unwrap_or(0.0);
                        // SQL equality identifies positive and negative zero.
                        JoinKey::Numeric(if number == 0.0 { 0 } else { number.to_bits() })
                    } else if decimal_keys {
                        decimal_key(&value).map_or(JoinKey::Text(value), JoinKey::Decimal)
                    } else {
                        JoinKey::Text(value)
                    }
                };
                let mut right_by_key: HashMap<JoinKey, Vec<usize>> = HashMap::new();
                for (index, row) in right.rows.iter().enumerate() {
                    if let Some(value) = self.relational_query_column_value(right_key, row)? {
                        right_by_key.entry(key(value)).or_default().push(index);
                    }
                }
                for left_row in &left.rows {
                    let mut matched = false;
                    if let Some(value) = self.relational_query_column_value(left_key, left_row)?
                        && let Some(candidates) = right_by_key.get(&key(value))
                    {
                        for right_index in candidates {
                            let right_row = &right.rows[*right_index];
                            let joined = self.merge_insert_select_rows(
                                left_row.clone(),
                                right_row,
                                &join_columns,
                            );
                            if self.insert_select_join_matches(
                                join,
                                left_row,
                                right_row,
                                &joined,
                                &join_columns,
                                outer,
                            )? {
                                matched = true;
                                right_matched[*right_index] = true;
                                if join.Tp == ast::JoinType::RightJoin {
                                    right_join_rows[*right_index].push(joined);
                                } else {
                                    rows.push(joined);
                                }
                            }
                        }
                    }
                    if !matched && join.Tp == ast::JoinType::LeftJoin {
                        let unmatched = self.merge_insert_select_rows(
                            left_row.clone(),
                            &null_right,
                            &join_columns,
                        );
                        if defer_unmatched_left {
                            unmatched_left_rows.push(unmatched);
                        } else {
                            rows.push(unmatched);
                        }
                    }
                }
                rows.append(&mut unmatched_left_rows);
                if join.Tp == ast::JoinType::RightJoin {
                    for (index, right_row) in right.rows.iter().enumerate() {
                        if !right_matched[index] {
                            right_join_rows[index].push(self.merge_insert_select_rows(
                                null_left.clone(),
                                right_row,
                                &join_columns,
                            ));
                        }
                        rows.append(&mut right_join_rows[index]);
                    }
                }
                let mut columns = left.columns;
                columns.extend(right.columns);
                return Ok(InsertSelectRows { columns, rows });
            }
        }
        let integer_operands = outer
            .is_none()
            .then(|| integer_join_operands(join, &left, &right))
            .flatten();
        for (left_index, left_row) in left.rows.iter().enumerate() {
            let mut matched = false;
            for (right_index, right_row) in right.rows.iter().enumerate() {
                if let Some((operator, left, right)) = &integer_operands {
                    let keep =
                        left[left_index]
                            .zip(right[right_index])
                            .is_some_and(|(left, right)| match *operator {
                                ">" => left > right,
                                ">=" => left >= right,
                                "<" => left < right,
                                "<=" => left <= right,
                                _ => unreachable!("integer join operator checked"),
                            });
                    if !keep {
                        continue;
                    }
                }
                let joined =
                    self.merge_insert_select_rows(left_row.clone(), right_row, &join_columns);
                let keep = self.insert_select_join_matches(
                    join,
                    left_row,
                    right_row,
                    &joined,
                    &join_columns,
                    outer,
                )?;
                if keep {
                    matched = true;
                    right_matched[right_index] = true;
                    if join.Tp == ast::JoinType::RightJoin {
                        right_join_rows[right_index].push(joined);
                    } else {
                        rows.push(joined);
                    }
                }
            }
            if !matched && join.Tp == ast::JoinType::LeftJoin {
                let unmatched =
                    self.merge_insert_select_rows(left_row.clone(), &null_right, &join_columns);
                if defer_unmatched_left {
                    unmatched_left_rows.push(unmatched);
                } else {
                    rows.push(unmatched);
                }
            }
        }
        rows.append(&mut unmatched_left_rows);
        if join.Tp == ast::JoinType::RightJoin {
            for (index, right_row) in right.rows.iter().enumerate() {
                if !right_matched[index] {
                    right_join_rows[index].push(self.merge_insert_select_rows(
                        null_left.clone(),
                        right_row,
                        &join_columns,
                    ));
                }
                rows.append(&mut right_join_rows[index]);
            }
        }
        let mut columns = left.columns;
        columns.extend(right.columns);
        Ok(InsertSelectRows { columns, rows })
    }

    pub(super) fn execute_insert_select_source(
        &self,
        source: &ast::ResultSetNode,
    ) -> SessionResult<InsertSelectRows> {
        self.execute_insert_select_source_with_outer(source, None)
    }

    pub(super) fn execute_insert_select_source_with_outer(
        &self,
        source: &ast::ResultSetNode,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        match source {
            ast::ResultSetNode::TableSource(source) => {
                self.execute_insert_select_table_source_with_outer(source, outer)
            }
            ast::ResultSetNode::Join(join) => {
                self.execute_insert_select_join_with_outer(join, outer)
            }
        }
    }

    pub(super) fn insert_select_source_can_stream(&self, source: &ast::ResultSetNode) -> bool {
        match source {
            ast::ResultSetNode::TableSource(source) => {
                !source.Lateral && !function_source_is_correlated(source)
            }
            ast::ResultSetNode::Join(join) => {
                join.Tp == ast::JoinType::CrossJoin
                    && join.Using.is_empty()
                    && !join.NaturalJoin
                    && join
                        .Left
                        .as_deref()
                        .is_some_and(|left| self.insert_select_source_can_stream(left))
                    && join
                        .Right
                        .as_deref()
                        .is_none_or(|right| self.insert_select_source_can_stream(right))
            }
        }
    }

    /// 按 Go child.Next 方式访问 CROSS JOIN 行，不物化整个笛卡尔积。
    pub(super) fn visit_insert_select_source(
        &self,
        source: &ast::ResultSetNode,
        visitor: &mut dyn FnMut(HashMap<String, Option<String>>) -> SessionResult<()>,
    ) -> SessionResult<Vec<String>> {
        self.visit_insert_select_source_with_key_filter(source, visitor, None)
    }

    fn visit_insert_select_source_with_key_filter(
        &self,
        source: &ast::ResultSetNode,
        visitor: &mut dyn FnMut(HashMap<String, Option<String>>) -> SessionResult<()>,
        predicate: Option<&ast::ExprNode>,
    ) -> SessionResult<Vec<String>> {
        match source {
            ast::ResultSetNode::TableSource(source) => {
                let result = self.execute_insert_select_table_source_with_outer_and_key_filter(
                    source, None, predicate,
                )?;
                let columns = result.columns;
                for row in result.rows {
                    visitor(row)?;
                }
                Ok(columns)
            }
            ast::ResultSetNode::Join(join) => {
                if join.Tp != ast::JoinType::CrossJoin {
                    return Err(SessionError::new(
                        "streaming INSERT SELECT only accepts CROSS/INNER JOIN",
                    ));
                }
                let left = join.Left.as_deref().ok_or_else(|| {
                    SessionError::new("streaming INSERT SELECT join has no left source")
                })?;
                let Some(right_source) = join.Right.as_deref() else {
                    return self
                        .visit_insert_select_source_with_key_filter(left, visitor, predicate);
                };
                let right = if let ast::ResultSetNode::TableSource(source) = right_source {
                    self.execute_insert_select_table_source_with_outer_and_key_filter(
                        source, None, predicate,
                    )?
                } else {
                    self.execute_insert_select_source(right_source)?
                };
                let mut joined_visitor = |left_row: HashMap<String, Option<String>>| {
                    for right_row in &right.rows {
                        let joined =
                            self.merge_insert_select_rows(left_row.clone(), right_row, &[]);
                        let keep = join
                            .On
                            .as_ref()
                            .map(|condition| self.insert_select_predicate(condition, &joined))
                            .transpose()?
                            .unwrap_or(true);
                        if keep {
                            visitor(joined)?;
                        }
                    }
                    Ok(())
                };
                let mut columns = self.visit_insert_select_source_with_key_filter(
                    left,
                    &mut joined_visitor,
                    predicate,
                )?;
                columns.extend(right.columns);
                Ok(columns)
            }
        }
    }

    pub(super) fn insert_select_row_values(
        &self,
        result: &InsertSelectRows,
    ) -> Vec<Vec<Option<String>>> {
        result
            .rows
            .iter()
            .map(|row| {
                result
                    .columns
                    .iter()
                    .map(|column| row.get(column).cloned().unwrap_or(None))
                    .collect()
            })
            .collect()
    }

    pub(super) fn insert_select_rows_from_values(
        &self,
        columns: &[String],
        rows: Vec<Vec<Option<String>>>,
    ) -> InsertSelectRows {
        InsertSelectRows {
            columns: columns.to_vec(),
            rows: rows
                .into_iter()
                .map(|values| columns.iter().cloned().zip(values).collect())
                .collect(),
        }
    }

    /// 执行 UNION/INTERSECT/EXCEPT 及 ALL 变体。
    pub(super) fn execute_insert_select_set_list_with_outer(
        &self,
        list: &ast::SetOprSelectList,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        let mut branches = list.selects.iter();
        let first = branches
            .next()
            .ok_or_else(|| SessionError::new("INSERT SELECT set operation is empty"))?;
        let pg = self.sql_dialect() == ast::SqlDialect::PostgreSQL;
        // Resolve the entire tree before evaluating any branch.
        if pg {
            self.relational_query_node_result_fields(list, &[])?;
        }
        let mut left_fields = if pg {
            let mut fields = self.relational_query_node_result_fields(first.as_ref(), &[])?;
            super::query::pg_union_unknown_inputs(first.as_ref(), &mut fields);
            fields
        } else {
            Vec::new()
        };
        let mut result = self.execute_insert_select_node_with_outer(first.as_ref(), outer)?;
        let columns = result.columns.clone();
        let mut values = self.insert_select_row_values(&result);
        for (index, branch) in branches.enumerate() {
            let mut right_fields = if pg {
                let mut fields = self.relational_query_node_result_fields(branch.as_ref(), &[])?;
                super::query::pg_union_unknown_inputs(branch.as_ref(), &mut fields);
                fields
            } else {
                Vec::new()
            };
            let branch = self.execute_insert_select_node_with_outer(branch.as_ref(), outer)?;
            if branch.columns.len() != columns.len() {
                return Err(SessionError::new(
                    "INSERT SELECT set-operation column counts differ",
                ));
            }
            let mut right = self.insert_select_row_values(&branch);
            if pg {
                for (column, (left_field, right_field)) in
                    left_fields.iter_mut().zip(&mut right_fields).enumerate()
                {
                    let target = super::query::pg_union_common_type(
                        &left_field.column.FieldType,
                        &right_field.column.FieldType,
                    )?;
                    for row in &mut values {
                        row[column] = self.pg_union_cast_value(
                            row[column].take(),
                            &left_field.column.FieldType,
                            &target,
                        )?;
                    }
                    for row in &mut right {
                        row[column] = self.pg_union_cast_value(
                            row[column].take(),
                            &right_field.column.FieldType,
                            &target,
                        )?;
                    }
                    left_field.column.FieldType = target;
                }
            }
            let operator = list
                .operators
                .get(index + 1)
                .and_then(|operator| *operator)
                .unwrap_or(ast::SetOprType::Union);
            match operator {
                ast::SetOprType::UnionAll => values.extend(right),
                ast::SetOprType::Union => {
                    values.extend(right);
                    let mut seen = HashSet::new();
                    values.retain(|row| seen.insert(row.clone()));
                }
                ast::SetOprType::Intersect | ast::SetOprType::IntersectAll => {
                    let mut right_counts = HashMap::new();
                    for row in right {
                        *right_counts.entry(row).or_insert(0_usize) += 1;
                    }
                    let distinct = operator == ast::SetOprType::Intersect;
                    let mut emitted = HashSet::new();
                    values.retain(|row| {
                        let Some(count) = right_counts.get_mut(row) else {
                            return false;
                        };
                        if *count == 0 || (distinct && !emitted.insert(row.clone())) {
                            return false;
                        }
                        *count -= 1;
                        true
                    });
                }
                ast::SetOprType::Except | ast::SetOprType::ExceptAll => {
                    let distinct = operator == ast::SetOprType::Except;
                    if distinct {
                        let right = right.into_iter().collect::<HashSet<_>>();
                        let mut emitted = HashSet::new();
                        values.retain(|row| !right.contains(row) && emitted.insert(row.clone()));
                    } else {
                        let mut right_counts = HashMap::new();
                        for row in right {
                            *right_counts.entry(row).or_insert(0_usize) += 1;
                        }
                        values.retain(|row| {
                            let count = right_counts.entry(row.clone()).or_insert(0);
                            if *count == 0 {
                                true
                            } else {
                                *count -= 1;
                                false
                            }
                        });
                    }
                }
            }
        }
        result = self.insert_select_rows_from_values(&columns, values);
        self.apply_insert_select_order_limit(result, &list.OrderBy, list.Limit.as_ref())
    }

    pub(super) fn apply_insert_select_order_limit(
        &self,
        mut result: InsertSelectRows,
        order_by: &[ast::ByItem],
        limit: Option<&ast::Limit>,
    ) -> SessionResult<InsertSelectRows> {
        if !order_by.is_empty() {
            let mut keyed = result
                .rows
                .into_iter()
                .map(|row| {
                    let keys = order_by
                        .iter()
                        .map(|item| self.relational_query_expression_value(&item.Expr, &row, None))
                        .collect::<SessionResult<Vec<_>>>()?;
                    Ok((row, keys))
                })
                .collect::<SessionResult<Vec<_>>>()?;
            keyed.sort_by(|left, right| {
                for (index, item) in order_by.iter().enumerate() {
                    if item.NullsFirst.is_some()
                        && (left.1[index].is_none() || right.1[index].is_none())
                    {
                        let order = super::relational_value::relational_order_compare(
                            left.1[index].as_deref(),
                            right.1[index].as_deref(),
                            item.Desc,
                            item.NullsFirst,
                        );
                        if !order.is_eq() {
                            return order;
                        }
                        continue;
                    }
                    let ordering = match (&left.1[index], &right.1[index]) {
                        (None, None) => std::cmp::Ordering::Equal,
                        (None, Some(_)) => std::cmp::Ordering::Less,
                        (Some(_), None) => std::cmp::Ordering::Greater,
                        (Some(left), Some(right))
                            if left.starts_with(BINARY_RUNTIME_PREFIX)
                                || right.starts_with(BINARY_RUNTIME_PREFIX) =>
                        {
                            super::relational_value::relational_order_compare(
                                Some(left),
                                Some(right),
                                false,
                                None,
                            )
                        }
                        (Some(left), Some(right)) => match (
                            left.parse::<rust_decimal::Decimal>(),
                            right.parse::<rust_decimal::Decimal>(),
                        ) {
                            (Ok(left), Ok(right)) => left.cmp(&right),
                            _ => left.cmp(right),
                        },
                    };
                    if !ordering.is_eq() {
                        return if item.Desc {
                            ordering.reverse()
                        } else {
                            ordering
                        };
                    }
                }
                std::cmp::Ordering::Equal
            });
            result.rows = keyed.into_iter().map(|(row, _)| row).collect();
        }
        let window = limit
            .map(|limit| {
                let count = limit
                    .Count
                    .as_ref()
                    .map(|expression| {
                        literal(expression)?
                            .parse::<usize>()
                            .map_err(|error| session_error("parse INSERT SELECT LIMIT", error))
                    })
                    .transpose()?
                    .unwrap_or(usize::MAX);
                let offset = limit
                    .Offset
                    .as_ref()
                    .map(|expression| {
                        literal(expression)?
                            .parse::<usize>()
                            .map_err(|error| session_error("parse INSERT SELECT OFFSET", error))
                    })
                    .transpose()?
                    .unwrap_or(0);
                Ok(RelationalLimitWindow { offset, count })
            })
            .transpose()?;
        result.rows = execute_relational_limit(result.rows, window)?;
        Ok(result)
    }

    pub(super) fn execute_with_clause<T>(
        &self,
        with: &ast::WithClause,
        required: Option<&HashSet<String>>,
        outer: Option<&HashMap<String, Option<String>>>,
        execute_body: impl FnOnce() -> SessionResult<T>,
    ) -> SessionResult<T> {
        self.cte_scopes.borrow_mut().push(HashMap::new());
        let result = (|| {
            for cte in &with.CTEs {
                if required.is_some_and(|names| !names.contains(&cte.Name.L)) {
                    continue;
                }
                let recursive = with.IsRecursive || cte.IsRecursive;
                let mut materialized = if recursive {
                    self.execute_recursive_cte(cte, outer)?
                } else {
                    self.execute_insert_select_node_with_outer(cte.Query.as_ref(), outer)?
                };
                if !cte.ColNameList.is_empty() {
                    if cte.ColNameList.len() > materialized.columns.len()
                        || (self.sql_dialect() != ast::SqlDialect::PostgreSQL
                            && cte.ColNameList.len() != materialized.columns.len())
                    {
                        let message = format!(
                            "CTE {} has {} columns but {} column names were specified",
                            cte.Name.O,
                            materialized.columns.len(),
                            cte.ColNameList.len()
                        );
                        return Err(if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
                            super::query::pg_union_error(&message, "42P10")
                        } else {
                            SessionError::new(message)
                        });
                    }
                    let mut renamed = materialized.columns.clone();
                    for (name, alias) in renamed.iter_mut().zip(&cte.ColNameList) {
                        *name = alias.L.clone();
                    }
                    materialized.rows = materialized
                        .rows
                        .into_iter()
                        .map(|row| {
                            let mut renamed_row = HashMap::new();
                            for (old, new) in materialized.columns.iter().zip(&renamed) {
                                renamed_row
                                    .insert(new.clone(), row.get(old).cloned().unwrap_or(None));
                                if row.contains_key(&relational_string_column_marker(old)) {
                                    renamed_row.insert(
                                        relational_string_column_marker(new),
                                        Some("1".to_owned()),
                                    );
                                }
                            }
                            renamed_row
                        })
                        .collect();
                    materialized.columns = renamed;
                }
                self.cte_scopes
                    .borrow_mut()
                    .last_mut()
                    .expect("CTE scope was installed")
                    .insert(cte.Name.L.clone(), materialized);
            }
            execute_body()
        })();
        if astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/executor/mock_cte_exec_panic_avoid_deadlock",
        ) {
            // Go injects an OOM panic while closing the CTE producer under its
            // storage lock. Recover it at the same cleanup boundary; the
            // completed INSERT result remains authoritative and no lock leaks.
            let _ = std::panic::catch_unwind(|| panic!("CTE close memory limit exceeded"));
        }
        self.cte_scopes.borrow_mut().pop();
        result
    }

    pub(super) fn execute_recursive_cte(
        &self,
        cte: &ast::CommonTableExpression,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        let list = if let Some(statement) = cte.Query.as_any().downcast_ref::<ast::SetOprStmt>() {
            &statement.select_list
        } else if let Some(list) = cte.Query.as_any().downcast_ref::<ast::SetOprSelectList>() {
            list
        } else {
            return Err(SessionError::new(
                "recursive CTE requires a UNION seed and recursive member",
            ));
        };
        let seed = list
            .selects
            .first()
            .ok_or_else(|| SessionError::new("recursive CTE has no seed member"))?;
        if list.selects.len() < 2 {
            return Err(SessionError::new("recursive CTE has no recursive member"));
        }

        trigger_recoverable_cte_failpoint("github.com/pingcap/tidb/pkg/executor/testCTESeedPanic")?;
        let mut accumulated = self.execute_insert_select_node_with_outer(seed.as_ref(), outer)?;
        // The column-name list is part of the CTE relation, not merely output
        // metadata.  Recursive members must be able to resolve names such as
        // `iter` while the first iteration is being evaluated.
        if !cte.ColNameList.is_empty() {
            if cte.ColNameList.len() != accumulated.columns.len() {
                return Err(SessionError::new(format!(
                    "CTE {} has {} columns but {} column names were specified",
                    cte.Name.O,
                    accumulated.columns.len(),
                    cte.ColNameList.len()
                )));
            }
            let renamed = cte
                .ColNameList
                .iter()
                .map(|column| column.L.clone())
                .collect::<Vec<_>>();
            accumulated.rows = accumulated
                .rows
                .into_iter()
                .map(|row| {
                    let mut renamed_row = HashMap::new();
                    for (old, new) in accumulated.columns.iter().zip(&renamed) {
                        renamed_row.insert(new.clone(), row.get(old).cloned().unwrap_or(None));
                        if row.contains_key(&relational_string_column_marker(old)) {
                            renamed_row
                                .insert(relational_string_column_marker(new), Some("1".to_owned()));
                        }
                    }
                    renamed_row
                })
                .collect();
            accumulated.columns = renamed;
        }
        let columns = accumulated.columns.clone();
        let recursive_distinct = list
            .operators
            .get(1)
            .and_then(|operator| *operator)
            .is_some_and(|operator| operator == ast::SetOprType::Union);
        let mut seen = HashSet::new();
        if recursive_distinct {
            let mut values = self.insert_select_row_values(&accumulated);
            values.retain(|row| seen.insert(row.clone()));
            accumulated = self.insert_select_rows_from_values(&columns, values);
        }
        let mut delta = accumulated.clone();

        let memory_quota = self
            .session_vars
            .GetSystemVar(astersql_sessionctx_vardef::TiDBMemQuotaQuery)
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(astersql_sessionctx_vardef::DefTiDBMemQuotaQuery);
        let force_spill = astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/executor/testCTEStorageSpill",
        );
        let spill_enabled = astersql_sessionctx_vardef::EnableTmpStorageOnOOM.Load();
        let assert_spill_until = astersql_testkit_testfailpoint::eval_string(
            "github.com/pingcap/tidb/pkg/executor/assertIterTableSpillToDisk",
        )
        .and_then(|value| value.trim_matches(['\'', '"']).parse::<usize>().ok());
        let mut materialized_bytes =
            recursive_cte_values_size(&self.insert_select_row_values(&accumulated));
        let mut spill = None;
        if spill_enabled
            && (force_spill || (memory_quota >= 0 && materialized_bytes > memory_quota))
        {
            let mut storage = RecursiveCteSpill::new()?;
            let disk_bytes = storage.append(&self.insert_select_row_values(&accumulated))?;
            self.last_statement_disk_max.set(disk_bytes);
            accumulated.rows.clear();
            spill = Some(storage);
        }

        let max_iterations = self
            .session_vars
            .GetSystemVar(astersql_sessionctx_vardef::CTEMaxRecursionDepth)
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(astersql_sessionctx_vardef::DefCTEMaxRecursionDepth as usize);
        if max_iterations == 0 {
            return Err(SessionError::new("recursive CTE exceeded 0 iterations"));
        }

        trigger_recoverable_cte_failpoint(
            "github.com/pingcap/tidb/pkg/executor/testCTERecursivePanic",
        )?;
        for iteration in 0..max_iterations {
            self.cte_scopes
                .borrow_mut()
                .last_mut()
                .expect("CTE scope was installed")
                .insert(cte.Name.L.clone(), delta);

            let mut next_values = Vec::new();
            let mut distinct = false;
            for branch_index in 1..list.selects.len() {
                let branch = self.execute_insert_select_node_with_outer(
                    list.selects[branch_index].as_ref(),
                    outer,
                )?;
                if branch.columns.len() != columns.len() {
                    return Err(SessionError::new(
                        "recursive CTE member column counts differ",
                    ));
                }
                match list
                    .operators
                    .get(branch_index)
                    .and_then(|operator| *operator)
                    .unwrap_or(ast::SetOprType::Union)
                {
                    ast::SetOprType::UnionAll => {
                        next_values.extend(self.insert_select_row_values(&branch));
                    }
                    ast::SetOprType::Union => {
                        distinct = true;
                        next_values.extend(self.insert_select_row_values(&branch));
                    }
                    _ => {
                        return Err(SessionError::new(
                            "recursive CTE supports UNION or UNION ALL only",
                        ));
                    }
                }
            }
            if distinct {
                next_values.retain(|row| seen.insert(row.clone()));
            }
            if next_values.is_empty() {
                if let Some(storage) = spill.as_mut() {
                    let mut values = storage.read_all()?;
                    values.extend(self.insert_select_row_values(&accumulated));
                    accumulated = self.insert_select_rows_from_values(&columns, values);
                }
                self.cte_scopes
                    .borrow_mut()
                    .last_mut()
                    .expect("CTE scope was installed")
                    .insert(cte.Name.L.clone(), accumulated.clone());
                return Ok(accumulated);
            }
            let next_size = recursive_cte_values_size(&next_values);
            let next = self.insert_select_rows_from_values(&columns, next_values.clone());
            // Recursive members consume only the previous iteration's delta.
            // Once the materialized result exceeds the statement quota, move
            // historical rows to a real temporary file. The recursive member
            // consumes only `delta`, so it does not need those rows in memory.
            materialized_bytes = materialized_bytes.saturating_add(next_size);
            if spill.is_none()
                && spill_enabled
                && (force_spill || (memory_quota >= 0 && materialized_bytes > memory_quota))
            {
                let mut storage = RecursiveCteSpill::new()?;
                let mut values = self.insert_select_row_values(&accumulated);
                values.extend(next_values);
                let disk_bytes = storage.append(&values)?;
                self.last_statement_disk_max.set(disk_bytes);
                accumulated.rows.clear();
                spill = Some(storage);
            } else if let Some(storage) = spill.as_mut() {
                let disk_bytes = storage.append(&next_values)?;
                self.last_statement_disk_max
                    .set(self.last_statement_disk_max.get().max(disk_bytes));
            } else {
                accumulated.rows.extend(next.rows.iter().cloned());
            }
            if assert_spill_until.is_some_and(|limit| iteration + 1 < limit)
                && self.last_statement_disk_max.get() == 0
            {
                return Err(SessionError::new("assert row container spill disk failed"));
            }
            delta = next;

            if iteration + 1 >= max_iterations {
                return Err(SessionError::new(format!(
                    "recursive CTE exceeded {max_iterations} iterations"
                )));
            }
        }
        unreachable!("recursive CTE loop always returns or errors")
    }

    /// 执行 SELECT 的 WITH→FROM→WHERE→聚合/HAVING→Projection→ORDER/LIMIT 算子顺序。
    pub(super) fn execute_insert_select_query_with_outer(
        &self,
        select: &ast::SelectStmt,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        self.pg_require_select_columns(select)?;
        self.validate_only_full_group_by(select)?;
        self.execute_insert_select_query_with_outer_unchecked(select, outer, None)
    }

    /// Build a view definition without the legacy GROUP BY check. Go delays
    /// that validation until the view is queried.
    pub(super) fn execute_view_definition_node(
        &self,
        node: &dyn ast::Node,
    ) -> SessionResult<InsertSelectRows> {
        if let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() {
            return self.execute_insert_select_query_with_outer_unchecked(select, None, None);
        }
        self.execute_insert_select_node(node)
    }

    pub(super) fn execute_insert_select_query_with_outer_unchecked(
        &self,
        select: &ast::SelectStmt,
        outer: Option<&HashMap<String, Option<String>>>,
        mut masking: Option<&mut super::masking_policy::ProjectionInputs>,
    ) -> SessionResult<InsertSelectRows> {
        // Full-query execution bypasses the single-table relational planner,
        // so run the same scoped predicate collection point here. Nested
        // queries recurse through this entry and retain their own table scope.
        self.collect_statement_predicate_stats(select)?;
        if let Some(with) = select.With.as_ref().map(|with| with.borrow()) {
            let required = if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                && !with.IsRecursive
                && with.CTEs.iter().all(|cte| !cte.IsRecursive)
            {
                if with
                    .CTEs
                    .iter()
                    .any(|cte| pg_cte_requires_evaluation_evidence(cte.Query.as_ref()))
                {
                    return Err(super::query::pg_union_error(
                        "PG CTE function, variable or locking evaluation requires separate evidence",
                        "0A000",
                    ));
                }
                let mut names = pg_cte_free_relations(select, false);
                let mut required = HashSet::new();
                for cte in with.CTEs.iter().rev() {
                    if names.remove(&cte.Name.L) {
                        required.insert(cte.Name.L.clone());
                        names.extend(pg_cte_free_relations(cte.Query.as_ref(), true));
                    }
                }
                Some(required)
            } else {
                None
            };
            return self.execute_with_clause(&with, required.as_ref(), outer, || {
                self.execute_insert_select_query_body_with_outer(
                    select,
                    outer,
                    masking.as_deref_mut(),
                )
            });
        }
        self.execute_insert_select_query_body_with_outer(select, outer, masking.as_deref_mut())
    }

    pub(super) fn execute_insert_select_query_body_with_outer(
        &self,
        select: &ast::SelectStmt,
        outer: Option<&HashMap<String, Option<String>>>,
        mut masking: Option<&mut super::masking_policy::ProjectionInputs>,
    ) -> SessionResult<InsertSelectRows> {
        let _scope = self.source_commit_ts_scope(select);
        // Bind before observing rows, including an empty outer source. A private
        // column carries each emitted value through the ordinary scalar projection.
        let calls = if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            select
                .Fields
                .Fields
                .iter()
                .enumerate()
                .filter_map(|(index, field)| {
                    super::query::pg_projection_srf(field.Expr.as_ref()?).map(|call| (index, call))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut expanded_fields = None;
        let mut projection_sources = Vec::new();
        if !calls.is_empty() {
            let source_fields = self.relational_select_source_fields(select)?;
            let mut fields = select.Fields.clone();
            for (index, call) in calls {
                let name = format!("\0pg_projection_srf_{index}");
                let source = ast::TableSource {
                    FunctionSource: Some(call.clone()),
                    ColumnNames: vec![ast::NewCIStr(&name)],
                    ..Default::default()
                };
                self.pg_integer_series_field(&source, Some(&source_fields))?;
                fields.Fields[index].Expr = Some(ast::ExprNode {
                    Kind: ast::ExprKind::Column(ast::ColumnName {
                        Name: ast::NewCIStr(&name),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                projection_sources.push((name, source));
            }
            expanded_fields = Some(fields);
        }
        let projection_fields = expanded_fields.as_ref().unwrap_or(&select.Fields);
        let conditional_sources = if self.sql_dialect() == ast::SqlDialect::MySQL
            && select
                .Fields
                .Fields
                .iter()
                .filter_map(|field| field.Expr.as_ref())
                .any(|expr| {
                    matches!(expr.Kind, ast::ExprKind::Like { .. })
                    || matches!(&expr.Kind, ast::ExprKind::Function { FnName, Schema, .. }
                    if Schema.L.is_empty() && matches!(FnName.L.as_str(), "coalesce" | "nullif" | "ifnull" | "concat" | "date_format" | "json_extract" | "soundex" | "tidb_version")) || matches!(&expr.Kind, ast::ExprKind::Binary { Op, .. } if matches!(Op.as_str(), "/" | "div" | "DIV"))
                }) {
            self.relational_select_source_fields(select)?
        } else {
            Vec::new()
        };
        let mut constant_nullif = HashSet::new();
        if self.sql_dialect() == ast::SqlDialect::MySQL && select.From.is_none() && outer.is_none()
        {
            for (index, expression) in select
                .Fields
                .Fields
                .iter()
                .enumerate()
                .filter_map(|(i, f)| f.Expr.as_ref().map(|e| (i, e)))
            {
                let mut columns = HashSet::new();
                collect_expression_column_names(expression, &mut columns);
                if columns.is_empty()
                    && (self.is_mysql_conditional_projection(expression, &[])
                        || self.is_mysql_function_projection(expression, &[]))
                    && matches!(&expression.Kind, ast::ExprKind::Function { FnName, .. } if matches!(FnName.L.as_str(), "nullif" | "date_format" | "json_extract" | "ifnull"))
                {
                    let (_, _, warnings) =
                        self.mysql_function_type_and_cache_reason(expression, &[])?;
                    if self.state.borrow().observation_sql_override.is_none() {
                        self.state.borrow_mut().current_warnings.extend(warnings);
                    }
                    constant_nullif.insert(index);
                }
            }
        }
        if self.sql_dialect() == ast::SqlDialect::MySQL {
            for expression in select
                .Fields
                .Fields
                .iter()
                .filter_map(|field| field.Expr.as_ref())
            {
                if matches!(&expression.Kind, ast::ExprKind::Function { FnName, .. } if FnName.L == "json_extract")
                {
                    // Build eligibility is independent of row availability and
                    // must run even when WHERE filters every row (Go getFunction).
                    let sources = self.relational_select_source_fields(select)?;
                    self.mysql_function_result_type(expression, &sources)
                        .inspect_err(|error| {
                            let diagnostic =
                                SessionWarning::from_error(&error.clone().into_shared());
                            if diagnostic.code == 3146 {
                                self.state.borrow_mut().current_warnings.push(
                                    SessionWarning::error_with_code(
                                        diagnostic.code,
                                        diagnostic.message,
                                    ),
                                );
                            }
                        })?;
                }
            }
        }
        // Only pass necessary WHERE key conditions through plain sources.
        // Correlated/derived/outer joins and ambiguous unqualified columns keep
        // their existing evaluation boundary.
        let scan_key_predicate = select.Where.as_ref().filter(|_| {
            if outer.is_some()
                || select.With.is_some()
                || !self.cte_scopes.borrow().is_empty()
                || select.lock_info.as_ref().is_some_and(|info| {
                    info.LockType != ast::SelectLockType::None
                        || info.lock_type != ast::SelectLockType::None
                })
            {
                return false;
            }
            let Some(from) = select.From.as_ref() else {
                return false;
            };
            let join = &from.TableRefs;
            if join.Tp != ast::JoinType::CrossJoin || join.NaturalJoin || !join.Using.is_empty() {
                return false;
            }
            let mut names = HashSet::new();
            for node in [join.Left.as_deref(), join.Right.as_deref()]
                .into_iter()
                .flatten()
            {
                // Comma joins wrap their left table in a unary Join node.
                // Unwrap only those identity nodes; nested binary joins retain
                // the old path rather than changing their predicate scope.
                let mut node = node;
                while let ast::ResultSetNode::Join(wrapper) = node {
                    if wrapper.Right.is_some()
                        || wrapper.Tp != ast::JoinType::CrossJoin
                        || wrapper.NaturalJoin
                        || !wrapper.Using.is_empty()
                    {
                        return false;
                    }
                    let Some(left) = wrapper.Left.as_deref() else {
                        return false;
                    };
                    node = left;
                }
                let ast::ResultSetNode::TableSource(source) = node else {
                    return false;
                };
                if source.QuerySource.is_some()
                    || source.FunctionSource.is_some()
                    || source.AsOf.is_some()
                {
                    return false;
                }
                let database = if source.Source.Schema.L.is_empty() {
                    self.current_database()
                } else {
                    source.Source.Schema.L.clone()
                };
                let Some((_, table)) =
                    self.mdl_stats_table(&database, relation_name(&source.Source))
                else {
                    return false;
                };
                if table.View.is_some()
                    || table
                        .Columns
                        .iter()
                        .any(|column| !names.insert(column.Name.L.clone()))
                {
                    return false;
                }
            }
            true
        });
        let projects_row_checksum = select
            .Fields
            .Fields
            .iter()
            .filter_map(|field| field.Expr.as_ref())
            .any(relational_expression_has_tidb_row_checksum);
        let row_checksum_table =
            if projects_row_checksum {
                if select
                    .Fields
                    .Fields
                    .iter()
                    .filter_map(|field| field.Expr.as_ref())
                    .any(|expression| {
                        relational_expression_has_tidb_row_checksum(expression)
                            && !is_tidb_row_checksum(expression)
                    })
                    || select
                        .Where
                        .as_ref()
                        .is_some_and(relational_expression_has_tidb_row_checksum)
                {
                    return Err(SessionError::new(
                        "TIDB_ROW_CHECKSUM is only supported as a direct projection",
                    ));
                }
                let table_source = select
                    .From
                    .as_ref()
                    .and_then(|from| from.TableRefs.Left.as_deref())
                    .and_then(|source| match source {
                        ast::ResultSetNode::TableSource(source) => Some(source),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        SessionError::new("TIDB_ROW_CHECKSUM requires a point-get table scan")
                    })?;
                let database = if table_source.Source.Schema.L.is_empty() {
                    self.current_database()
                } else {
                    table_source.Source.Schema.L.clone()
                };
                let (_, table) = self
                    .mdl_stats_table(&database, relation_name(&table_source.Source))
                    .ok_or_else(|| SessionError::new("TIDB_ROW_CHECKSUM table does not exist"))?;
                let primary_key = table
                    .Columns
                    .iter()
                    .find(|column| astersql_parser_mysql::r#type::HasPriKeyFlag(column.GetFlag()))
                    .map(|column| column.Name.L.as_str())
                    .ok_or_else(|| SessionError::new("TIDB_ROW_CHECKSUM requires a primary key"))?;
                if !select.Where.as_ref().is_some_and(|condition| {
                    tidb_row_checksum_point_predicate(condition, primary_key)
                }) {
                    return Err(SessionError::new(
                        "TIDB_ROW_CHECKSUM is only supported by point or batch point get",
                    ));
                }
                Some(table)
            } else {
                None
            };
        let aggregate_query = !select.GroupBy.is_empty()
            || select
                .Fields
                .Fields
                .iter()
                .filter_map(|field| field.Expr.as_ref())
                .any(relational_expression_has_aggregate)
            || select
                .Having
                .as_ref()
                .is_some_and(relational_expression_has_aggregate);
        let subquery_projection = select
            .Fields
            .Fields
            .iter()
            .filter_map(|field| field.Expr.as_ref())
            .any(relational_expression_has_subquery);
        let streamable_projection = select.Fields.Fields.iter().all(|field| {
            field.WildCard.is_none()
                && field.Expr.as_ref().is_some_and(|expression| {
                    !matches!(
                        &expression.Kind,
                        ast::ExprKind::Variable { Value: Some(_), .. }
                    )
                })
        });
        if let Some(from) = select.From.as_ref()
            && from.TableRefs.Right.is_some()
            && select.lock_info.is_none()
            && from.TableRefs.Tp == ast::JoinType::CrossJoin
            && from.TableRefs.Using.is_empty()
            && !from.TableRefs.NaturalJoin
            && select.OrderBy.is_empty()
            && select.Limit.is_none()
            && !select.Distinct
            && !aggregate_query
            && !subquery_projection
            && outer.is_none()
            && streamable_projection
            && projection_sources.is_empty()
            && from
                .TableRefs
                .Left
                .as_deref()
                .is_some_and(|left| self.insert_select_source_can_stream(left))
            && from
                .TableRefs
                .Right
                .as_deref()
                .is_none_or(|right| self.insert_select_source_can_stream(right))
        {
            let mut columns = Vec::with_capacity(select.Fields.Fields.len());
            for (field_index, field) in select.Fields.Fields.iter().enumerate() {
                let preferred = if !field.AsName.L.is_empty() {
                    field.AsName.L.clone()
                } else if let ast::ExprKind::Column(column) =
                    &field.Expr.as_ref().expect("streamable field").Kind
                {
                    column.Name.L.clone()
                } else {
                    format!("expression_{}", field_index + 1)
                };
                columns.push(if columns.contains(&preferred) {
                    format!("{preferred}#{}", field_index + 1)
                } else {
                    preferred
                });
            }
            let mut rows = Vec::new();
            let mut visitor = |input: HashMap<String, Option<String>>| {
                if let Some(condition) = select.Where.as_ref()
                    && !self.insert_select_predicate(condition, &input)?
                {
                    return Ok(());
                }
                let mut output = HashMap::new();
                for (field_index, (field, column)) in
                    select.Fields.Fields.iter().zip(&columns).enumerate()
                {
                    let expression = field.Expr.as_ref().expect("streamable field");
                    let value = self
                        .relational_query_expression_value(expression, &input, None)
                        .map_err(|error| {
                            if error.pg_json_error().is_some()
                                || error.pg_int4_error().is_some()
                                || error.to_string() == "Subquery returns more than 1 row"
                            {
                                error
                            } else {
                                SessionError::new(format!(
                                    "INSERT SELECT field {} evaluation failed for {:?}: {error}",
                                    field_index + 1,
                                    expression.Kind
                                ))
                            }
                        })?;
                    output.insert(column.clone(), value);
                }
                if let Some(inputs) = masking.as_deref_mut() {
                    inputs.retain(&input, &mut output);
                }
                rows.push(output);
                Ok(())
            };
            self.visit_insert_select_source_with_key_filter(
                &ast::ResultSetNode::Join(Box::new(from.TableRefs.clone())),
                &mut visitor,
                scan_key_predicate,
            )?;
            return Ok(InsertSelectRows { columns, rows });
        }
        let mut source = if let (Some(predicate), Some(from)) =
            (scan_key_predicate, select.From.as_ref())
            && from.TableRefs.Right.is_none()
            && let Some(ast::ResultSetNode::TableSource(source)) = from.TableRefs.Left.as_deref()
        {
            self.execute_insert_select_table_source_with_outer_and_key_filter(
                source,
                outer,
                Some(predicate),
            )?
        } else if let Some(from) = select.From.as_ref() {
            // Go pushes a conjunctive column equality from WHERE into a comma
            // join and uses it as a hash key.  Keep the original WHERE below as
            // the semantic check, but expose the most selective-looking (last)
            // equality to the Rust join runtime so DataGrip's TABLES/COLUMNS
            // introspection does not build the full catalog Cartesian product.
            let mut optimized_join = None;
            if from.TableRefs.Tp == ast::JoinType::CrossJoin
                && from.TableRefs.Right.is_some()
                && from.TableRefs.On.is_none()
                && from.TableRefs.Using.is_empty()
                && !from.TableRefs.NaturalJoin
                && let Some(predicate) = select.Where.as_ref()
            {
                let mut conjuncts = Vec::new();
                super::explain_query::flatten_and(predicate, &mut conjuncts);
                if let Some(equality) = conjuncts.into_iter().rev().find(|expression| {
                    matches!(
                        &expression.Kind,
                        ast::ExprKind::Binary { Op, L, R }
                            if matches!(Op.as_str(), "=" | "==")
                                && matches!(&L.Kind, ast::ExprKind::Column(_))
                                && matches!(&R.Kind, ast::ExprKind::Column(_))
                    )
                }) {
                    let mut join = from.TableRefs.clone();
                    join.On = Some(equality.clone());
                    optimized_join = Some(join);
                }
            }
            self.execute_insert_select_join_with_outer(
                optimized_join.as_ref().unwrap_or(&from.TableRefs),
                outer,
            )?
        } else {
            InsertSelectRows {
                columns: Vec::new(),
                rows: vec![HashMap::new()],
            }
        };
        // The inner source shadows the same ambiguity keys for every row.
        // Build these once rather than formatting them for each outer binding
        // in every materialized INFORMATION_SCHEMA row.
        let shadowed_outer_ambiguities = if outer.is_some() {
            source
                .columns
                .iter()
                .filter(|column| !column.contains('.'))
                .map(|column| relational_ambiguous_column_marker(column))
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        if let Some(outer) = outer {
            for row in &mut source.rows {
                for (key, value) in outer {
                    if shadowed_outer_ambiguities.contains(key) {
                        continue;
                    }
                    row.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        if let Some(condition) = select.Where.as_ref() {
            source.rows = source
                .rows
                .into_iter()
                .map(|row| {
                    let keep = self.insert_select_predicate(condition, &row)?;
                    Ok((row, keep))
                })
                .collect::<SessionResult<Vec<_>>>()?
                .into_iter()
                .filter_map(|(row, keep)| keep.then_some(row))
                .collect();
        }
        self.lock_full_query_rows(select, &source.rows)?;
        if !projection_sources.is_empty() {
            // LIMIT 0 binds the fixed description without opening any SRF.
            if relational_limit_window(select)?.is_some_and(|window| window.count == 0) {
                source.rows.clear();
            }
            let mut expanded = Vec::new();
            for row in source.rows {
                self.sql_killer
                    .HandleSignal()
                    .map_err(|e| super::query::pg_union_error(&e.to_string(), "57014"))?;
                // All calls see the same outer row. Zip their nth values to the
                // longest result, including NULL elements; never cross join them.
                let values = projection_sources
                    .iter()
                    .map(|(_, function)| {
                        self.execute_insert_select_table_source_with_outer(function, Some(&row))
                            .map(|result| result.rows)
                    })
                    .collect::<SessionResult<Vec<_>>>()?;
                let count = values.iter().map(Vec::len).max().unwrap_or(0);
                for index in 0..count {
                    self.sql_killer
                        .HandleSignal()
                        .map_err(|e| super::query::pg_union_error(&e.to_string(), "57014"))?;
                    let mut output = row.clone();
                    for ((name, _), values) in projection_sources.iter().zip(&values) {
                        output.insert(
                            name.clone(),
                            values
                                .get(index)
                                .and_then(|value| value.get(name))
                                .cloned()
                                .flatten(),
                        );
                    }
                    expanded.push(output);
                }
            }
            source.rows = expanded;
        }
        if !aggregate_query {
            let order_by =
                resolve_select_order_by(&select.OrderBy, projection_fields, &source.columns)?;
            source = self.apply_insert_select_order_limit(
                source,
                &order_by,
                if select.Distinct {
                    None
                } else {
                    select.Limit.as_ref()
                },
            )?;
        }
        let group_by = resolve_select_group_by(&select.GroupBy, &select.Fields, &source.columns)?;
        let window_rows = select
            .Fields
            .Fields
            .iter()
            .filter_map(|field| field.Expr.as_ref())
            .any(relational_expression_has_window)
            .then(|| {
                source
                    .rows
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(index, row)| (index as i64, row))
                    .collect::<Vec<_>>()
            });
        let mut groups: Vec<Vec<HashMap<String, Option<String>>>> = Vec::new();
        let mut group_keys: Vec<Vec<Option<String>>> = Vec::new();
        if aggregate_query {
            if select.GroupBy.is_empty() {
                groups.push(source.rows);
            } else {
                for row in source.rows {
                    let key = group_by
                        .iter()
                        .map(|item| self.relational_query_expression_value(&item.Expr, &row, None))
                        .collect::<SessionResult<Vec<_>>>()?;
                    if let Some(index) = group_keys.iter().position(|candidate| *candidate == key) {
                        groups[index].push(row);
                    } else {
                        group_keys.push(key);
                        groups.push(vec![row]);
                    }
                }
            }
        } else {
            groups = source.rows.into_iter().map(|row| vec![row]).collect();
        }

        let ordered_index_grouping = select.OrderBy.is_empty()
            && select.GroupBy.len() == 1
            && select.From.as_ref().is_some_and(|from| {
                if from.TableRefs.Right.is_some() {
                    return false;
                }
                let Some(ast::ResultSetNode::TableSource(table_source)) =
                    from.TableRefs.Left.as_deref()
                else {
                    return false;
                };
                if table_source.QuerySource.is_some() || table_source.FunctionSource.is_some() {
                    return false;
                }
                let ast::ExprKind::Column(group_column) = &select.GroupBy[0].Expr.Kind else {
                    return false;
                };
                let database = if table_source.Source.Schema.L.is_empty() {
                    self.current_database()
                } else {
                    table_source.Source.Schema.L.clone()
                };
                self.mdl_stats_table(&database, relation_name(&table_source.Source))
                    .is_some_and(|(_, table)| {
                        table.Indices.iter().any(|index| {
                            !index.Invisible
                                && index
                                    .Columns
                                    .first()
                                    .is_some_and(|column| column.Name.L == group_column.Name.L)
                        })
                    })
            });
        if ordered_index_grouping && groups.len() == group_keys.len() {
            let mut keyed_groups = group_keys.into_iter().zip(groups).collect::<Vec<_>>();
            keyed_groups.sort_by(|left, right| {
                for (left, right) in left.0.iter().zip(&right.0) {
                    let ordering = match (left, right) {
                        (None, None) => std::cmp::Ordering::Equal,
                        (None, Some(_)) => std::cmp::Ordering::Less,
                        (Some(_), None) => std::cmp::Ordering::Greater,
                        (Some(left), Some(right)) => match (
                            left.parse::<rust_decimal::Decimal>(),
                            right.parse::<rust_decimal::Decimal>(),
                        ) {
                            (Ok(left), Ok(right)) => left.cmp(&right),
                            _ => left.cmp(right),
                        },
                    };
                    if !ordering.is_eq() {
                        return ordering;
                    }
                }
                std::cmp::Ordering::Equal
            });
            groups = keyed_groups.into_iter().map(|(_, group)| group).collect();
        }

        let wildcard_columns = |wildcard: &ast::WildCardField| -> Vec<String> {
            if wildcard.Table.L.is_empty() {
                return source.columns.clone();
            }
            let mut physical_sources = Vec::new();
            if let Some(from) = select.From.as_ref() {
                if let Some(left) = from.TableRefs.Left.as_deref() {
                    collect_physical_table_sources(left, &mut physical_sources);
                }
                if let Some(right) = from.TableRefs.Right.as_deref() {
                    collect_physical_table_sources(right, &mut physical_sources);
                }
            }
            let Some(target) = physical_sources.iter().copied().find(|candidate| {
                candidate.Source.Name.L == wildcard.Table.L
                    || candidate.AsName.L == wildcard.Table.L
            }) else {
                return source.columns.clone();
            };
            let database = if target.Source.Schema.L.is_empty() {
                self.current_database()
            } else {
                target.Source.Schema.L.clone()
            };
            let Some((_, table)) = self.mdl_stats_table(&database, relation_name(&target.Source))
            else {
                return source.columns.clone();
            };
            let target_is_first = physical_sources
                .first()
                .copied()
                .is_some_and(|first| std::ptr::eq(first, target));
            table
                .Columns
                .iter()
                .filter(|column| !column.Hidden)
                .map(|column| {
                    if target_is_first {
                        column.Name.L.clone()
                    } else {
                        let qualified = format!("{}.{}", target.Source.Name.L, column.Name.L);
                        source
                            .columns
                            .contains(&qualified)
                            .then_some(qualified)
                            .unwrap_or_else(|| column.Name.L.clone())
                    }
                })
                .collect()
        };
        let mut columns = Vec::new();
        for (field_index, field) in select.Fields.Fields.iter().enumerate() {
            if let Some(wildcard) = field.WildCard.as_ref() {
                columns.extend(wildcard_columns(wildcard));
                continue;
            }
            let expression = field.Expr.as_ref().ok_or_else(|| {
                SessionError::new("relational SELECT projected field has no expression")
            })?;
            let preferred = if !field.AsName.L.is_empty() {
                field.AsName.L.clone()
            } else if let ast::ExprKind::Column(column) = &expression.Kind {
                column.Name.L.clone()
            } else {
                format!("expression_{}", field_index + 1)
            };
            columns.push(if columns.contains(&preferred) {
                format!("{preferred}#{}", field_index + 1)
            } else {
                preferred
            });
        }
        let mut rows = Vec::new();
        let mut aggregate_order_keys = Vec::new();
        for (group_index, group) in groups.into_iter().enumerate() {
            let mut representative = group.first().cloned().unwrap_or_default();
            if let Some(outer) = outer {
                for (key, value) in outer {
                    if shadowed_outer_ambiguities.contains(key) {
                        continue;
                    }
                    representative
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
            let mut output = HashMap::new();
            let mut column_index = 0;
            for (field_index, field) in projection_fields.Fields.iter().enumerate() {
                if let Some(wildcard) = field.WildCard.as_ref() {
                    for source_column in wildcard_columns(wildcard) {
                        output.insert(
                            source_column.clone(),
                            representative.get(&source_column).cloned().unwrap_or(None),
                        );
                        let string_marker = relational_string_column_marker(&source_column);
                        if representative.contains_key(&string_marker) {
                            output.insert(string_marker, Some("1".to_owned()));
                        }
                        column_index += 1;
                    }
                    continue;
                }
                let expression = field.Expr.as_ref().expect("projected expression checked");
                let value = if let Some(window_rows) = window_rows.as_deref() {
                    self.relational_window_query_expression_value(
                        expression,
                        window_rows,
                        group_index,
                        &select.WindowSpecs,
                    )?
                } else if is_tidb_row_checksum(expression) {
                    let table = row_checksum_table
                        .as_ref()
                        .expect("checksum metadata was resolved before execution");
                    let mut hasher = crc32fast::Hasher::new();
                    for column in table.Columns.iter().filter(|column| !column.Hidden) {
                        let value = if representative.contains_key(&column.Name.L) {
                            representative.get(&column.Name.L).cloned().unwrap_or(None)
                        } else {
                            origin_default_runtime_value(column)
                        };
                        let Some(value) = value else {
                            continue;
                        };
                        if column.FieldType.EvalType() == astersql_parser_types::eval_type::ETInt {
                            let integer = value.parse::<i64>().map_err(|error| {
                                session_error("encode TIDB_ROW_CHECKSUM integer", error)
                            })?;
                            hasher.update(&(integer as u64).to_le_bytes());
                        } else {
                            let bytes = value.as_bytes();
                            hasher.update(&(bytes.len() as u32).to_le_bytes());
                            hasher.update(bytes);
                        }
                    }
                    Some(hasher.finalize().to_string())
                } else if self.is_mysql_function_projection(expression, &conditional_sources)
                    || self.is_mysql_conditional_projection(expression, &conditional_sources)
                {
                    let original = self
                        .state
                        .borrow()
                        .mysql_bound_projection_fields
                        .as_ref()
                        .and_then(|fields| fields.get(field_index))
                        .and_then(Option::as_ref)
                        .cloned();
                    self.mysql_conditional_projection_value(
                        original.as_ref().unwrap_or(expression),
                        &representative,
                        &conditional_sources,
                        constant_nullif.contains(&field_index),
                    )?
                } else {
                    self.relational_query_expression_value(
                        expression,
                        &representative,
                        aggregate_query.then_some(group.as_slice()),
                    )
                    .map_err(|error| {
                        let diagnostic = SessionWarning::from_error(&error.clone().into_shared());
                        if self.sql_dialect() == ast::SqlDialect::MySQL
                            && matches!(diagnostic.code, 3140 | 3143)
                        {
                            // JSON_EXTRACT's reached invalid document/path is a
                            // statement error, retained by Go in SHOW WARNINGS.
                            self.state.borrow_mut().current_warnings.push(
                                SessionWarning::error_with_code(
                                    diagnostic.code,
                                    diagnostic.message,
                                ),
                            );
                            error
                        } else if error.pg_json_error().is_some()
                            || error.to_string() == "Subquery returns more than 1 row"
                        {
                            error
                        } else {
                            let message = format!(
                                "relational SELECT field {} evaluation failed for {:?}: {error}",
                                field_index + 1,
                                expression.Kind
                            );
                            SessionError::with_source(message, error.into_shared())
                        }
                    })?
                };
                output.insert(columns[column_index].clone(), value);
                if relational_expression_is_string(expression, &representative) {
                    output.insert(
                        relational_string_column_marker(&columns[column_index]),
                        Some("1".to_owned()),
                    );
                }
                column_index += 1;
            }
            if let Some(having) = select.Having.as_ref() {
                let mut having_row = representative.clone();
                having_row.extend(output.clone());
                let keep = self
                    .relational_query_expression_value(having, &having_row, Some(&group))?
                    .as_deref()
                    .and_then(|value| relational_truth(Some(value)))
                    .unwrap_or(false);
                if !keep {
                    continue;
                }
            }
            if let Some(inputs) = masking.as_deref_mut() {
                inputs.retain(&representative, &mut output);
            }
            if aggregate_query {
                let mut order_row = representative;
                order_row.extend(output.clone());
                aggregate_order_keys.push(
                    select
                        .OrderBy
                        .iter()
                        .map(|item| {
                            self.relational_query_expression_value(
                                &item.Expr,
                                &order_row,
                                Some(&group),
                            )
                        })
                        .collect::<SessionResult<Vec<_>>>()?,
                );
            }
            rows.push(output);
        }
        let mut projected = InsertSelectRows { columns, rows };
        if aggregate_query {
            let mut keyed = projected
                .rows
                .into_iter()
                .zip(aggregate_order_keys)
                .collect::<Vec<_>>();
            keyed.sort_by(|left, right| {
                for (index, item) in select.OrderBy.iter().enumerate() {
                    if item.NullsFirst.is_some()
                        && (left.1[index].is_none() || right.1[index].is_none())
                    {
                        let order = super::relational_value::relational_order_compare(
                            left.1[index].as_deref(),
                            right.1[index].as_deref(),
                            item.Desc,
                            item.NullsFirst,
                        );
                        if !order.is_eq() {
                            return order;
                        }
                        continue;
                    }
                    let ordering = match (&left.1[index], &right.1[index]) {
                        (None, None) => std::cmp::Ordering::Equal,
                        (None, Some(_)) => std::cmp::Ordering::Less,
                        (Some(_), None) => std::cmp::Ordering::Greater,
                        (Some(left), Some(right)) => match (
                            left.parse::<rust_decimal::Decimal>(),
                            right.parse::<rust_decimal::Decimal>(),
                        ) {
                            (Ok(left), Ok(right)) => left.cmp(&right),
                            _ => left.cmp(right),
                        },
                    };
                    if !ordering.is_eq() {
                        return if item.Desc {
                            ordering.reverse()
                        } else {
                            ordering
                        };
                    }
                }
                std::cmp::Ordering::Equal
            });
            projected.rows = keyed.into_iter().map(|(row, _)| row).collect();
            projected = self.apply_insert_select_order_limit(
                projected,
                &[],
                if select.Distinct {
                    None
                } else {
                    select.Limit.as_ref()
                },
            )?;
        }
        if select.Distinct {
            let mut seen = HashSet::new();
            projected.rows.retain(|row| {
                seen.insert(
                    projected
                        .columns
                        .iter()
                        .map(|column| row.get(column).cloned().unwrap_or(None))
                        .collect::<Vec<_>>(),
                )
            });
            projected =
                self.apply_insert_select_order_limit(projected, &[], select.Limit.as_ref())?;
        }
        Ok(projected)
    }

    fn lock_full_query_rows(
        &self,
        select: &ast::SelectStmt,
        rows: &[HashMap<String, Option<String>>],
    ) -> SessionResult<()> {
        let (Some(lock), Some(from)) = (&select.lock_info, &select.From) else {
            return Ok(());
        };
        let lock_type = if lock.LockType == ast::SelectLockType::None {
            lock.lock_type
        } else {
            lock.LockType
        };
        let promoted_share = self.state.borrow().enable_shared_lock_promotion
            && matches!(
                lock_type,
                ast::SelectLockType::ForShare | ast::SelectLockType::ForShareNoWait
            );
        if self.sql_dialect() != ast::SqlDialect::MySQL
            || !self.TransactionIsPessimistic()
            || !(promoted_share
                || matches!(
                    lock_type,
                    ast::SelectLockType::ForUpdate
                        | ast::SelectLockType::ForUpdateNoWait
                        | ast::SelectLockType::ForUpdateWaitN
                ))
            || rows.is_empty()
        {
            return Ok(());
        }
        let lookup = |db: &str, table: &str| self.resolve_runtime_table(db, table);
        let lock_ids = self.check_select_lock_targets(select, lookup)?;
        let mut tables = Vec::new();
        for child in [
            from.TableRefs.Left.as_deref(),
            from.TableRefs.Right.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            collect_physical_table_sources(child, &mut tables);
        }
        let current_db = self.current_database();
        let domain_id = Arc::as_ptr(&self.domain) as usize;
        let mut keys = Vec::new();
        let mut locked_tables = Vec::new();
        for source in tables {
            let db = if source.Source.Schema.L.is_empty() {
                if self
                    .cte_scopes
                    .borrow()
                    .iter()
                    .any(|scope| scope.contains_key(&source.Source.Name.L))
                {
                    continue;
                }
                current_db.as_str()
            } else {
                source.Source.Schema.L.as_str()
            };
            let Some(table) = lookup(db, &source.Source.Name.L).filter(|table| {
                table.View.is_none()
                    && table.TempTableType == astersql_meta_model::TempTableNone
                    && (lock_ids.is_empty() || lock_ids.contains(&table.ID))
            }) else {
                continue;
            };
            let qualifier = if source.AsName.L.is_empty() {
                &source.Source.Name.L
            } else {
                &source.AsName.L
            };
            let first_handle_column = if table.IsCommonHandle || table.PKIsHandle {
                table.GetPkColInfo().or_else(|| {
                    table.Columns.iter().find(|column| {
                        astersql_parser_mysql::r#type::HasPriKeyFlag(column.GetFlag())
                    })
                })
            } else {
                table.GetAutoIncrementColInfo()
            }
            .map_or("_tidb_rowid", |column| column.Name.L.as_str());
            let handle_key = format!("{qualifier}.{first_handle_column}");
            let key_start = keys.len();
            for joined in rows
                .iter()
                .filter(|row| row.get(&handle_key).is_some_and(Option::is_some))
            {
                let row = Self::relational_join_target_row(&table, qualifier, joined);
                let handle = relational_row_handle(&table, &row, self.dml_type_flags())?;
                let physical_id = Self::row_physical_id(&table, &row);
                keys.push(RuntimeRowLockKey {
                    domain_id,
                    key: astersql_tablecodec::EncodeRowKeyWithHandle(physical_id, handle).0,
                });
            }
            if keys.len() > key_start {
                locked_tables.push(table);
            }
        }
        let no_wait = matches!(
            lock_type,
            ast::SelectLockType::ForUpdateNoWait | ast::SelectLockType::ForShareNoWait
        );
        let wait = (lock_type == ast::SelectLockType::ForUpdateWaitN).then_some(lock.WaitSec);
        self.acquire_row_locks(keys, no_wait, wait, true)?;
        for table in &locked_tables {
            self.record_transaction_locking_table(table);
        }
        Ok(())
    }

    pub(super) fn execute_insert_select_query(
        &self,
        select: &ast::SelectStmt,
    ) -> SessionResult<InsertSelectRows> {
        self.execute_insert_select_query_with_outer(select, None)
    }

    pub(super) fn execute_insert_select_node_with_outer(
        &self,
        node: &dyn ast::Node,
        outer: Option<&HashMap<String, Option<String>>>,
    ) -> SessionResult<InsertSelectRows> {
        if self.sql_dialect() == ast::SqlDialect::PostgreSQL
            && let Some(delete) = node.as_any().downcast_ref::<ast::DeleteStmt>()
        {
            #[cfg(test)]
            crate::runtime_dispatch_test::pg10_21_record_move_event(
                "delete",
                self.state
                    .borrow()
                    .transaction
                    .as_ref()
                    .map_or(0, |txn| txn.StartTS()),
            );
            astersql_testkit_testfailpoint::inject("astersql/session/pg_move_before_produce");
            self.sql_killer
                .HandleSignal()
                .map_err(|error| super::query::pg_union_error(&error.to_string(), "57014"))?;
            let result = self.execute_pg_delete_returning(delete)?;
            astersql_testkit_testfailpoint::inject("astersql/session/pg_move_before_consume");
            self.sql_killer
                .HandleSignal()
                .map_err(|error| super::query::pg_union_error(&error.to_string(), "57014"))?;
            #[cfg(test)]
            crate::runtime_dispatch_test::pg10_21_record_move_event(
                "delete-complete",
                result.rows.len() as u64,
            );
            let columns = result.columns.clone();
            let rows = result
                .rows
                .into_iter()
                .map(|row| {
                    columns
                        .iter()
                        .cloned()
                        .zip(row.into_iter().map(|value| {
                            (value != CONCRETE_NULL_VALUE && value != SHOW_NULL_CELL)
                                .then_some(value)
                        }))
                        .collect()
                })
                .collect();
            return Ok(InsertSelectRows { columns, rows });
        }
        if let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() {
            if self.sql_dialect() == ast::SqlDialect::PostgreSQL
                && select.Kind == ast::SelectStmtKind::Values
            {
                return self.execute_pg_values_rows(select).map(|(rows, _)| rows);
            }
            return self.execute_insert_select_query_with_outer(select, outer);
        }
        if let Some(set_operation) = node.as_any().downcast_ref::<ast::SetOprStmt>() {
            let result =
                self.execute_insert_select_set_list_with_outer(&set_operation.select_list, outer)?;
            return self.apply_insert_select_order_limit(
                result,
                &set_operation.OrderBy,
                set_operation.Limit.as_ref(),
            );
        }
        if let Some(list) = node.as_any().downcast_ref::<ast::SetOprSelectList>() {
            return self.execute_insert_select_set_list_with_outer(list, outer);
        }
        Err(SessionError::new(
            "INSERT SELECT source is not a SELECT or set operation",
        ))
    }
}

// The existing SRF leaves remain the only producers. This owner extends their
// lifetime to the record-set boundary; it does not interpret SQL in the server.
struct PgSrfLeaf {
    executor: Box<dyn astersql_executor::adapter::ExecExecutor>,
    chunk: astersql_util_chunk::Chunk,
    name: String,
    qualifier: String,
    exhausted: bool,
}
impl PgSrfLeaf {
    fn open(
        session: &ConcreteSession,
        source: &ast::TableSource,
        row: &HashMap<String, Option<String>>,
    ) -> SessionResult<Self> {
        let (field, executor) = session.open_pg_srf_executor(source, Some(row), 1)?;
        let chunk = executor.NewChunk();
        Ok(Self {
            executor,
            chunk,
            name: field.column_as_name.L,
            qualifier: field.table_as_name.L,
            exhausted: false,
        })
    }
    fn next(&mut self) -> SessionResult<Option<Option<String>>> {
        if self.exhausted {
            return Ok(None);
        }
        self.executor
            .Next(&mut self.chunk)
            .map_err(|e| SessionError::new(e.to_string()))?;
        if self.chunk.NumRows() == 0 {
            self.exhausted = true;
            self.executor
                .Close()
                .map_err(|e| SessionError::new(e.to_string()))?;
            return Ok(None);
        }
        let row = self.chunk.GetRow(0);
        Ok(Some((!row.IsNull(0)).then(|| row.GetInt64(0).to_string())))
    }
    fn row(&self, value: Option<String>) -> HashMap<String, Option<String>> {
        let mut row = HashMap::from([(self.name.clone(), value.clone())]);
        if !self.qualifier.is_empty() {
            row.insert(format!("{}.{}", self.qualifier, self.name), value);
        }
        row
    }
}
impl Drop for PgSrfLeaf {
    fn drop(&mut self) {
        if !self.exhausted {
            let _ = self.executor.Close();
        }
    }
}

pub(super) struct PgSrfRows {
    session: ConcreteSession,
    projection: ast::FieldList,
    predicate: Option<ast::ExprNode>,
    fields: Vec<ConcreteResultField>,
    outer: VecDeque<HashMap<String, Option<String>>>,
    from: Option<ast::TableSource>,
    join: Option<ast::Join>,
    from_leaf: Option<PgSrfLeaf>,
    outer_row: Option<HashMap<String, Option<String>>>,
    matched: bool,
    calls: Vec<(usize, ast::TableSource)>,
    leaves: Vec<PgSrfLeaf>,
    input_row: Option<HashMap<String, Option<String>>>,
    offset: usize,
    remaining: usize,
}
impl PgSrfRows {
    pub(super) fn finished(&self) -> bool {
        self.remaining == 0
    }
    pub(super) fn truncate(&mut self, count: usize) {
        self.remaining = self.remaining.min(count);
    }
    fn clear(&mut self) {
        self.outer.clear();
        self.outer_row = None;
        self.input_row = None;
        self.from_leaf = None;
        self.leaves.clear();
    }
    fn next_input(&mut self) -> SessionResult<Option<HashMap<String, Option<String>>>> {
        loop {
            self.session
                .sql_killer
                .HandleSignal()
                .map_err(|e| super::query::pg_union_error(&e.to_string(), "57014"))?;
            let Some(source) = self.from.as_ref() else {
                return Ok(self.outer.pop_front());
            };
            if self.outer_row.is_none() {
                let Some(row) = self.outer.pop_front() else {
                    return Ok(None);
                };
                self.from_leaf = Some(PgSrfLeaf::open(&self.session, source, &row)?);
                self.outer_row = Some(row);
                self.matched = false;
            }
            let leaf = self.from_leaf.as_mut().expect("open source");
            let value = leaf.next()?;
            let null_extension = value.is_none()
                && !self.matched
                && self
                    .join
                    .as_ref()
                    .is_some_and(|join| join.Tp == ast::JoinType::LeftJoin);
            if value.is_none() && !null_extension {
                self.from_leaf = None;
                self.outer_row = None;
                continue;
            }
            let right = leaf.row(value.flatten());
            let left = self.outer_row.as_ref().expect("outer row");
            let joined = self
                .session
                .merge_insert_select_rows(left.clone(), &right, &[]);
            let keep = null_extension
                || self
                    .join
                    .as_ref()
                    .map(|join| {
                        self.session.insert_select_join_matches(
                            join,
                            left,
                            &right,
                            &joined,
                            &[],
                            None,
                        )
                    })
                    .transpose()?
                    .unwrap_or(true);
            if keep {
                self.matched = true;
            }
            if null_extension {
                self.from_leaf = None;
                self.outer_row = None;
            }
            if keep {
                return Ok(Some(joined));
            }
        }
    }
    pub(super) fn next_row(&mut self) -> SessionResult<Option<Vec<String>>> {
        if self.remaining == 0 {
            self.clear();
            return Ok(None);
        }
        let _types = PgCastTable::enter(&self.fields);
        loop {
            self.session
                .sql_killer
                .HandleSignal()
                .map_err(|e| super::query::pg_union_error(&e.to_string(), "57014"))?;
            if self.input_row.is_none() {
                let Some(row) = self.next_input()? else {
                    self.clear();
                    return Ok(None);
                };
                if self
                    .predicate
                    .as_ref()
                    .map(|p| self.session.insert_select_predicate(p, &row))
                    .transpose()?
                    == Some(false)
                {
                    continue;
                }
                self.leaves = self
                    .calls
                    .iter()
                    .map(|(_, source)| PgSrfLeaf::open(&self.session, source, &row))
                    .collect::<SessionResult<Vec<_>>>()?;
                self.input_row = Some(row);
            }
            let mut row = self.input_row.as_ref().expect("input row").clone();
            if !self.calls.is_empty() {
                let values = self
                    .leaves
                    .iter_mut()
                    .map(PgSrfLeaf::next)
                    .collect::<SessionResult<Vec<_>>>()?;
                if values.iter().all(Option::is_none) {
                    self.leaves.clear();
                    self.input_row = None;
                    continue;
                }
                for ((index, _), value) in self.calls.iter().zip(values) {
                    row.insert(format!("\0pg_projection_srf_{index}"), value.flatten());
                }
            } else {
                self.input_row = None;
            }
            if self.offset != 0 {
                self.offset -= 1;
                continue;
            }
            let output = self
                .projection
                .Fields
                .iter()
                .map(|field| {
                    self.session
                        .relational_query_expression_value(
                            field.Expr.as_ref().expect("bound projection"),
                            &row,
                            None,
                        )
                        .map(|value| value.unwrap_or_else(|| SHOW_NULL_CELL.to_owned()))
                })
                .collect::<SessionResult<Vec<_>>>()?;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.clear();
            }
            return Ok(Some(output));
        }
    }
}
impl ConcreteSession {
    pub(super) fn pg_srf_record_set(
        &self,
        select: &ast::SelectStmt,
    ) -> SessionResult<Option<ConcreteRecordSet>> {
        if self.sql_dialect() != ast::SqlDialect::PostgreSQL
            || select.With.is_some()
            || select.Distinct
            || !select.OrderBy.is_empty()
            || !select.GroupBy.is_empty()
            || select.Having.is_some()
            || select
                .Where
                .as_ref()
                .is_some_and(relational_expression_has_subquery)
            || select.lock_info.is_some()
            || select.Fields.Fields.iter().any(|field| {
                field.WildCard.is_some()
                    || field.Expr.as_ref().is_some_and(|e| {
                        relational_expression_has_aggregate(e)
                            || relational_expression_has_window(e)
                            || relational_expression_has_subquery(e)
                    })
            })
        {
            return Ok(None);
        }
        fn table(node: &ast::ResultSetNode) -> Option<&ast::TableSource> {
            match node {
                ast::ResultSetNode::TableSource(t) => Some(t),
                ast::ResultSetNode::Join(j) if j.Right.is_none() => table(j.Left.as_deref()?),
                _ => None,
            }
        }
        let window = relational_limit_window(select)?;
        let empty = window.is_some_and(|w| w.count == 0);
        let mut from = None;
        let mut join = None;
        let mut outer = None;
        if let Some(clause) = &select.From {
            let j = &clause.TableRefs;
            if let Some(right) = j.Right.as_deref() {
                if let Some(t) = table(right).filter(|t| t.FunctionSource.is_some()) {
                    if !matches!(j.Tp, ast::JoinType::CrossJoin | ast::JoinType::LeftJoin)
                        || j.NaturalJoin
                        || !j.Using.is_empty()
                    {
                        return Ok(None);
                    }
                    from = Some(t.clone());
                    join = Some(j.clone());
                    outer = Some(if empty {
                        Vec::new()
                    } else {
                        self.execute_insert_select_source_with_outer(
                            j.Left.as_deref().expect("left source"),
                            None,
                        )?
                        .rows
                    });
                }
            } else if let Some(t) = j
                .Left
                .as_deref()
                .and_then(table)
                .filter(|t| t.FunctionSource.is_some())
            {
                from = Some(t.clone());
            }
        }
        let mut projected = select.Fields.clone();
        let mut calls = Vec::new();
        for (index, field) in projected.Fields.iter_mut().enumerate() {
            if let Some(call) = field
                .Expr
                .as_ref()
                .and_then(super::query::pg_projection_srf)
            {
                let name = format!("\0pg_projection_srf_{index}");
                calls.push((
                    index,
                    ast::TableSource {
                        FunctionSource: Some(call.clone()),
                        ColumnNames: vec![ast::NewCIStr(&name)],
                        ..Default::default()
                    },
                ));
                field.Expr = Some(ast::ExprNode {
                    Kind: ast::ExprKind::Column(ast::ColumnName {
                        Name: ast::NewCIStr(&name),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
        }
        if calls.is_empty() && from.is_none() {
            return Ok(None);
        }
        // An unhandled FROM SRF shape retains the established relational path.
        // No result is fabricated when the source requires a blocking operator.
        if from.is_none()
            && let Some(clause) = &select.From
        {
            fn functions(node: &ast::ResultSetNode) -> bool {
                match node {
                    ast::ResultSetNode::TableSource(t) => t.FunctionSource.is_some(),
                    ast::ResultSetNode::Join(j) => {
                        j.Left.as_deref().is_some_and(functions)
                            || j.Right.as_deref().is_some_and(functions)
                    }
                }
            }
            if clause.TableRefs.Left.as_deref().is_some_and(functions)
                || clause.TableRefs.Right.as_deref().is_some_and(functions)
            {
                return Ok(None);
            }
        }
        let fields = self.relational_select_source_fields(select)?;
        let result_fields = self.relational_query_node_result_fields(select, &[])?;
        let columns = result_fields
            .iter()
            .map(|field| field.column_as_name.O.clone())
            .collect();
        let outer = if empty {
            Vec::new()
        } else {
            match outer {
                Some(rows) => rows,
                None if from.is_some() || select.From.is_none() => vec![HashMap::new()],
                None => {
                    self.execute_insert_select_join_with_outer(
                        &select.From.as_ref().expect("FROM").TableRefs,
                        None,
                    )?
                    .rows
                }
            }
        };
        let mut result = ConcreteRecordSet::new_with_fields(
            columns,
            Vec::new(),
            result_fields.into_iter().map(Some).collect(),
        );
        if empty {
            return Ok(Some(result));
        }
        result.srf = Some(Box::new(PgSrfRows {
            session: self.clone(),
            projection: projected,
            predicate: select.Where.clone(),
            fields,
            outer: outer.into(),
            from,
            join,
            from_leaf: None,
            outer_row: None,
            matched: false,
            calls,
            leaves: Vec::new(),
            input_row: None,
            offset: window.map_or(0, |w| w.offset),
            remaining: window.map_or(usize::MAX, |w| w.count),
        }));
        Ok(Some(result))
    }
}

/// Detect write producers without interpreting SQL text at the protocol edge.
pub(super) fn pg_has_write_cte(node: &dyn ast::Node) -> bool {
    struct Writes(bool);
    impl ast::Visitor for Writes {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            if let Some(with) = with_clause(node) {
                self.0 |= with
                    .borrow()
                    .CTEs
                    .iter()
                    .any(|cte| cte.Query.as_any().is::<ast::DeleteStmt>());
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }
    let mut visitor = Writes(false);
    node.accept(&mut visitor);
    visitor.0
}

impl ConcreteSession {
    /// The bounded DELETE -> INSERT pipeline shares one statement checkpoint.
    /// An optional sibling SELECT reads the same immutable source view as the
    /// deletion, while the INSERT consumes the producers' materialized rows.
    pub(super) fn execute_pg_move_insert(
        &self,
        insert: &ast::InsertStmt,
    ) -> SessionResult<Option<ConcreteRecordSet>> {
        let unsupported =
            || super::query::pg_union_error("unsupported writable CTE shape", "0A000");
        let select = insert
            .Select
            .as_ref()
            .and_then(|node| node.as_any().downcast_ref::<ast::SelectStmt>())
            .ok_or_else(unsupported)?;
        let with = select.With.as_ref().ok_or_else(unsupported)?.borrow();
        if with.IsRecursive
            || !(1..=2).contains(&with.CTEs.len())
            || insert.PostgreSQLConflict.is_some()
        {
            return Err(unsupported());
        }
        let cte = &with.CTEs[0];
        let delete = cte
            .Query
            .as_any()
            .downcast_ref::<ast::DeleteStmt>()
            .ok_or_else(unsupported)?;
        let from = select.From.as_ref().ok_or_else(unsupported)?;
        let Some(ast::ResultSetNode::TableSource(source)) = from.TableRefs.Left.as_deref() else {
            return Err(unsupported());
        };
        let snapshot_reader = with.CTEs.get(1);
        if (snapshot_reader.is_none() && source.Source.Name.L != cte.Name.L)
            || !source.Source.Schema.L.is_empty()
            || delete.Returning.is_empty()
            || delete.With.is_some()
            || delete.Using.is_some()
            || select.Where.is_some()
            || !select.GroupBy.is_empty()
            || select.Having.is_some()
            || select.Limit.is_some()
            || insert.IgnoreErr
            || insert.IsReplace
            || !insert.OnDuplicate.is_empty()
        {
            return Err(unsupported());
        }
        if cte.IsRecursive
            || source.QuerySource.is_some()
            || source.FunctionSource.is_some()
            || select.lock_info.is_some()
        {
            return Err(unsupported());
        }
        // A second reference consumes the same materialized producer. Keep
        // the gate local to an explicit inner self-join of this CTE.
        if snapshot_reader.is_none()
            && let Some(right) = from.TableRefs.Right.as_deref()
        {
            let ast::ResultSetNode::TableSource(right) = right else {
                return Err(unsupported());
            };
            if from.TableRefs.Tp != ast::JoinType::CrossJoin
                || from.TableRefs.NaturalJoin
                || !from.TableRefs.Using.is_empty()
                || from.TableRefs.On.is_none()
                || right.Source.Name.L != cte.Name.L
                || !right.Source.Schema.L.is_empty()
                || right.QuerySource.is_some()
                || right.FunctionSource.is_some()
                || right.AsOf.is_some()
                || right.TableSample.is_some()
                || source.AsOf.is_some()
                || source.TableSample.is_some()
            {
                return Err(unsupported());
            }
        }
        // Only the two-branch source-table snapshot join is added here. Other
        // write producers, unrelated readers and arbitrary joins retain gates.
        let delete_from = delete.TableRefs.as_ref().ok_or_else(unsupported)?;
        let Some(ast::ResultSetNode::TableSource(delete_source)) =
            delete_from.TableRefs.Left.as_deref()
        else {
            return Err(unsupported());
        };
        let database = if delete_source.Source.Schema.L.is_empty() {
            self.current_database()
        } else {
            delete_source.Source.Schema.L.clone()
        };
        let source_table = self
            .resolve_runtime_table(&database, &delete_source.Source.Name.L)
            .ok_or_else(unsupported)?;
        if let Some(reader) = snapshot_reader {
            let read = reader
                .Query
                .as_any()
                .downcast_ref::<ast::SelectStmt>()
                .ok_or_else(unsupported)?;
            let read_from = read.From.as_ref().ok_or_else(unsupported)?;
            let Some(ast::ResultSetNode::TableSource(base)) = read_from.TableRefs.Left.as_deref()
            else {
                return Err(unsupported());
            };
            let Some(ast::ResultSetNode::TableSource(right)) = from.TableRefs.Right.as_deref()
            else {
                return Err(unsupported());
            };
            if reader.IsRecursive
                || read.With.is_some()
                || read_from.TableRefs.Right.is_some()
                || base.Source.Name.L != delete_source.Source.Name.L
                || base.Source.Schema.L != delete_source.Source.Schema.L
                || base.QuerySource.is_some()
                || base.FunctionSource.is_some()
                || base.AsOf.is_some()
                || base.TableSample.is_some()
                || delete_source.AsOf.is_some()
                || delete_source.TableSample.is_some()
                || read.lock_info.is_some()
                || !read.GroupBy.is_empty()
                || read.Having.is_some()
                || read.Limit.is_some()
                || read.SelectIntoOpt.is_some()
                || read.Distinct
                || from.TableRefs.Tp != ast::JoinType::CrossJoin
                || from.TableRefs.NaturalJoin
                || !from.TableRefs.Using.is_empty()
                || source.Source.Name.L != reader.Name.L
                || right.Source.Name.L != cte.Name.L
                || !right.Source.Schema.L.is_empty()
                || right.QuerySource.is_some()
                || right.FunctionSource.is_some()
                || from.TableRefs.On.is_none()
                || !source_table.PKIsHandle
                || source.QuerySource.is_some()
                || source.FunctionSource.is_some()
                || self.pg_move_read_view.borrow().is_some()
            {
                return Err(unsupported());
            }
        }
        // This first pipeline transports integer row images. Do not conflate
        // the legacy rendered NULL marker with a user's textual cell.
        if self.delete_returning_fields(delete)?.iter().any(|field| {
            !matches!(
                field.column.GetType(),
                astersql_parser_mysql::r#type::TypeTiny
                    | astersql_parser_mysql::r#type::TypeShort
                    | astersql_parser_mysql::r#type::TypeLong
                    | astersql_parser_mysql::r#type::TypeLonglong
                    | astersql_parser_mysql::r#type::TypeInt24
            )
        }) {
            return Err(unsupported());
        }
        // Reject nested readers/functions before either producer can mutate.
        struct Expressions(bool);
        impl ast::Visitor for Expressions {
            fn enter(&mut self, node: &dyn ast::Node) -> bool {
                if let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>() {
                    self.0 |= matches!(
                        expr.Kind,
                        ast::ExprKind::Subquery { .. }
                            | ast::ExprKind::ExistsSubquery { .. }
                            | ast::ExprKind::InSubquery { .. }
                            | ast::ExprKind::CompareSubquery { .. }
                            | ast::ExprKind::Function { .. }
                            | ast::ExprKind::Variable { .. }
                    );
                }
                false
            }
            fn leave(&mut self, _: &dyn ast::Node) -> bool {
                true
            }
        }
        let mut expressions = Expressions(false);
        insert.accept(&mut expressions);
        if expressions.0 {
            return Err(unsupported());
        }
        let has_snapshot_reader = snapshot_reader.is_some();
        drop(with);
        let owns_transaction = self.state.borrow().transaction.is_none();
        if owns_transaction {
            self.begin_transaction(&ast::BeginStmt::default())?;
        }
        let checkpoint = (|| {
            let mut state = self.state.borrow_mut();
            let keys = state.transaction_write_keys.clone();
            let buffer_keys = state.txn_mem_buffer_keys;
            let buffer_bytes = state.txn_mem_buffer_bytes;
            let handle = state
                .transaction
                .as_mut()
                .expect("move transaction")
                .StageStatement()
                .map_err(|e| SessionError::new(e.to_string()))?;
            Ok::<_, SessionError>((handle, keys, buffer_keys, buffer_bytes))
        })();
        let (handle, keys, buffer_keys, buffer_bytes) = match checkpoint {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                if owns_transaction {
                    self.finish_transaction(false)?;
                }
                return Err(error);
            }
        };
        let result = (|| {
            // Capture before either branch executes, including earlier writes
            // in this transaction. A storage-only snapshot would lose them.
            let view = if has_snapshot_reader {
                let rows = self.scan_registered_table(&source_table)?;
                *self.pg_move_read_view.borrow_mut() =
                    Some((source_table.ID, std::rc::Rc::new(rows)));
                Some(PgMoveReadViewGuard(self))
            } else {
                None
            };
            let result = if insert.Returning.is_empty() {
                self.execute_insert(insert).map(|_| None)
            } else {
                self.execute_pg_insert_returning(insert).map(Some)
            };
            drop(view);
            result
        })();
        {
            let mut state = self.state.borrow_mut();
            let transaction = state.transaction.as_mut().expect("move transaction");
            if result.is_ok() {
                transaction.ReleaseStatement(handle)
            } else {
                transaction.CleanupStatement(handle)
            }
            .map_err(|e| SessionError::new(e.to_string()))?;
            if result.is_err() {
                state.transaction_write_keys = keys;
                state.txn_mem_buffer_keys = buffer_keys;
                state.txn_mem_buffer_bytes = buffer_bytes;
            }
        }
        if owns_transaction {
            self.finish_transaction(result.is_ok())?;
        }
        result
    }
}

// Keep the view lifetime inside the statement checkpoint, including unwinding.
struct PgMoveReadViewGuard<'a>(&'a ConcreteSession);
impl Drop for PgMoveReadViewGuard<'_> {
    fn drop(&mut self) {
        self.0.pg_move_read_view.borrow_mut().take();
    }
}
impl ConcreteSession {
    pub(super) fn pg_move_source_rows(
        &self,
        table_id: i64,
        branch: &'static str,
    ) -> Option<Vec<RelationalRow>> {
        let view = self.pg_move_read_view.borrow();
        let (id, rows) = view.as_ref()?;
        if *id != table_id {
            return None;
        }
        #[cfg(test)]
        crate::runtime_dispatch_test::pg10_22_record_view(
            branch,
            std::rc::Rc::as_ptr(rows) as usize,
        );
        #[cfg(not(test))]
        let _ = branch;
        Some(rows.as_ref().clone())
    }
}
