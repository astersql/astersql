// Copyright 2026 AsterSQL.
//! PostgreSQL parameters, portal result formats and extended-query connection state.
use crate::conn::{CancellationToken, PreparedMetadata, QueryResult, TiDBContext};
use crate::conn_stmt::BinaryParam;
use crate::pg_conn::{sqlstate, write_error, write_message};
use crate::pg_transport::PgTransport;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct CatalogPortalResumeBarrierEvent {
    pub(crate) portal: String,
    pub(crate) offset: usize,
    pub(crate) cancel_token_addr: Option<usize>,
}

#[cfg(test)]
struct CatalogPortalResumeBarrierState {
    target_portal: Option<String>,
    wake_on_cancel: bool,
    entered: std::sync::mpsc::SyncSender<CatalogPortalResumeBarrierEvent>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static CATALOG_PORTAL_RESUME_BARRIER: std::sync::Mutex<Option<CatalogPortalResumeBarrierState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CatalogPortalResumeBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CatalogPortalResumeBarrierGuard {
    fn drop(&mut self) {
        let mut slot = CATALOG_PORTAL_RESUME_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
}

/// Install a deterministic one-shot barrier when resuming a cached catalog
/// portal (`portal.messages.is_some()` after `PortalSuspended`). Wakes directly
/// on `catalog_cancel` when `wake_on_cancel` is true.
#[cfg(test)]
pub(crate) fn install_catalog_portal_resume_barrier(
    target_portal: Option<&str>,
    wake_on_cancel: bool,
) -> (
    CatalogPortalResumeBarrierGuard,
    std::sync::mpsc::Receiver<CatalogPortalResumeBarrierEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = CATALOG_PORTAL_RESUME_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CatalogPortalResumeBarrierState {
        target_portal: target_portal.map(str::to_owned),
        wake_on_cancel,
        entered: entered_tx,
        release: release_rx,
    });
    (
        CatalogPortalResumeBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
fn maybe_pause_catalog_portal_resume_barrier(
    portal: &str,
    offset: usize,
    cancel: Option<&CancellationToken>,
) {
    let pending = {
        let mut slot = CATALOG_PORTAL_RESUME_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state
                .target_portal
                .as_ref()
                .is_none_or(|expected| expected == portal)
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let event = CatalogPortalResumeBarrierEvent {
            portal: portal.to_owned(),
            offset,
            cancel_token_addr: cancel.map(|token| token as *const CancellationToken as usize),
        };
        let _ = state.entered.send(event);
        loop {
            if state.wake_on_cancel && cancel.is_some_and(CancellationToken::is_cancelled) {
                break;
            }
            match state
                .release
                .recv_timeout(std::time::Duration::from_millis(5))
            {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
fn error(state: &'static str, message: &str) -> Error {
    (state, message.into())
}
fn engine(e: crate::conn::ConnError) -> Error {
    (sqlstate(&e), e.to_string())
}
/// Match PostgreSQL analysis/planning error boundaries without executing DML.
pub(crate) fn conflict_plan(sql: &str, context: &dyn TiDBContext, bind: bool) -> Result<()> {
    use astersql_parser_ast as ast;
    let (source, _) = crate::pg_sql::values_parameter_source(sql)?;
    let (statements, _) = astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL)
        .ParseSQL(&source, &[])
        .map_err(|e| error("42601", &e.to_string()))?;
    for statement in statements {
        let Some(insert) = statement.as_any().downcast_ref::<ast::InsertStmt>() else {
            continue;
        };
        let Some(clause) = &insert.PostgreSQLConflict else {
            continue;
        };
        if !crate::pg_result::supported_conflict_action(clause) {
            continue;
        }
        if bind || clause.Target == ast::PostgreSQLConflictTarget::Constraint {
            let name = insert
                .Table
                .as_ref()
                .and_then(|t| t.TableRefs.Left.as_deref())
                .and_then(|s| match s {
                    ast::ResultSetNode::TableSource(s) => Some(&s.Source),
                    _ => None,
                });
            if let (Some(name), Some(snapshot)) = (name, context.schema_snapshot()) {
                let current = context
                    .execute_query("SELECT DATABASE()", false, &CancellationToken::new())
                    .map_err(engine)?;
                let database = current
                    .first()
                    .and_then(|r| r.rows.first())
                    .and_then(|r| r.first());
                if let Some(crate::conn::Value::Text(database)) = database {
                    let tables = snapshot
                        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                        .map_err(|e| error("XX000", &e.to_string()))?;
                    if let Some(table) = tables
                        .iter()
                        .filter_map(|t| t.model_meta.as_ref())
                        .find(|t| t.Name.L == name.Name.L)
                    {
                        astersql_session::runtime::pg_conflict_arbiter(table, clause).map_err(
                            |e| {
                                (
                                    e.pg_array_error().map_or("XX000", |e| e.state),
                                    e.to_string(),
                                )
                            },
                        )?;
                    }
                }
            }
        }
        if bind {
            fn arithmetic(e: &ast::ExprNode) -> bool {
                match &e.Kind {
                    ast::ExprKind::Value(_) => true,
                    ast::ExprKind::Parentheses(e) => arithmetic(e),
                    ast::ExprKind::Binary { L, R, .. } => arithmetic(L) && arithmetic(R),
                    _ => false,
                }
            }
            // PostgreSQL plans immutable SET constants even if no row will
            // conflict or the action predicate will later skip the update.
            let expressions = insert.Lists.iter().flatten().chain(
                clause
                    .UpdateAssignments
                    .iter()
                    .map(|assignment| &assignment.Expr),
            );
            for expression in expressions.filter(|e| arithmetic(e)) {
                if let Err(e) =
                    astersql_session::dml_runtime::EvalExpr(expression, &HashMap::new(), None)
                {
                    if e.to_string() == "division by zero in DML expression" {
                        return Err(error("22012", &e.to_string()));
                    }
                }
            }
        }
    }
    Ok(())
}
struct Reader<'a> {
    bytes: &'a [u8],
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.bytes.len() {
            return Err(error("08P01", "truncated extended message"));
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }
    fn string_slice(&mut self) -> Result<&'a str> {
        let n = self
            .bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| error("08P01", "unterminated string"))?;
        let value = std::str::from_utf8(self.take(n)?).map_err(|_| error("08P01", "invalid UTF-8"))?;
        self.take(1)?;
        Ok(value)
    }
    fn string(&mut self) -> Result<String> {
        self.string_slice().map(str::to_owned)
    }
    fn count(&mut self) -> Result<usize> {
        let n = i16::from_be_bytes(self.take(2)?.try_into().unwrap());
        usize::try_from(n).map_err(|_| error("08P01", "negative count"))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn end(&self) -> Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(error("08P01", "trailing message bytes"))
        }
    }
}

/// Replace only indexed markers outside engine strings/comments. The mapping
/// records each occurrence, so repeated and out-of-order parameters remain bound.
pub(crate) fn markers(sql: &str) -> Result<(String, Vec<usize>)> {
    let bytes = sql.as_bytes();
    let mut output = Vec::new();
    let mut map = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        if matches!(bytes[i], b'\'' | b'"' | b'`') {
            let quote = bytes[i];
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    if bytes.get(i) == Some(&quote) {
                        i += 1;
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err(error("42601", "unterminated quoted SQL"));
            }
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            // Engine executable comments could expose hidden parameter markers.
            if matches!(bytes.get(i), Some(b'!') | Some(b'+')) {
                return Err(error(
                    "0A000",
                    "executable and hint comments are unsupported in prepared SQL",
                ));
            }
            while i < bytes.len() && !bytes[i..].starts_with(b"*/") {
                i += 1;
            }
            if i == bytes.len() {
                return Err(error("42601", "unterminated SQL comment"));
            }
            i += 2;
        } else if bytes[i..].starts_with(b"--") || bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'$' {
            i += 1;
            let number = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == number {
                return Err(error("0A000", "dollar quoting is unsupported"));
            }
            if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
                || bytes
                    .get(i)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            {
                return Err(error("42601", "parameter marker is part of an identifier"));
            }
            let index = sql[number..i]
                .parse::<usize>()
                .map_err(|_| error("42P02", "parameter index overflow"))?;
            if !(1..=32767).contains(&index) {
                return Err(error("42P02", "parameter index out of range"));
            }
            map.push(index - 1);
            output.push(b'?');
            continue;
        } else if bytes[i] == b'?' {
            return Err(error("42601", "use indexed PostgreSQL parameter markers"));
        } else {
            i += 1;
        }
        output.extend_from_slice(&bytes[start..i]);
    }
    Ok((String::from_utf8(output).unwrap(), map))
}

/// Source AST identities, ordered by their original byte positions. Explicit
/// casts can convert an already inferred source; direct assignment contexts
/// must agree when multiple initially unknown nodes share the same PG index.
pub(crate) fn indexed_parameter_contract(sql: &str) -> Result<Vec<(usize, usize, bool)>> {
    use astersql_parser_ast::{ExprKind, ExprNode, Node, SqlDialect, Visitor};
    #[derive(Default)]
    struct Parameters {
        markers: Vec<(usize, usize)>,
        assignments: std::collections::HashSet<usize>,
    }
    impl Visitor for Parameters {
        fn enter(&mut self, node: &dyn Node) -> bool {
            if let Some(expr) = node.as_any().downcast_ref::<ExprNode>() {
                if let (Some(index), ExprKind::ParamMarker { Offset }) =
                    (expr.PostgreSQLParameterIndex(), &expr.Kind)
                {
                    self.markers.push((usize::from(index) - 1, *Offset));
                }
            }
            let assignments = if let Some(insert) = node
                .as_any()
                .downcast_ref::<astersql_parser_ast::InsertStmt>()
            {
                insert.Lists.iter().flatten().collect::<Vec<_>>()
            } else if let Some(update) = node
                .as_any()
                .downcast_ref::<astersql_parser_ast::UpdateStmt>()
            {
                update
                    .List
                    .iter()
                    .map(|assignment| &assignment.Expr)
                    .collect()
            } else {
                Vec::new()
            };
            for mut source in assignments {
                while let ExprKind::Parentheses(inner) = &source.Kind {
                    source = inner;
                }
                if let ExprKind::ParamMarker { Offset } = source.Kind {
                    self.assignments.insert(Offset);
                }
            }
            false
        }
        fn leave(&mut self, _: &dyn Node) -> bool {
            true
        }
    }
    let (source_sql, row_insertions) = crate::pg_sql::values_parameter_source(sql)?;
    let (statements, _) = astersql_parser::Parser::with_dialect(SqlDialect::PostgreSQL)
        .ParseSQL(&source_sql, &[])
        .map_err(|_| error("42601", "invalid PostgreSQL parameter source"))?;
    let mut visitor = Parameters::default();
    for statement in statements {
        statement.accept(&mut visitor);
    }
    visitor.markers.sort_by_key(|(_, offset)| *offset);
    Ok(visitor
        .markers
        .into_iter()
        .map(|(index, offset)| {
            let added = row_insertions
                .iter()
                .enumerate()
                .filter(|(n, start)| **start + n * 4 < offset)
                .count()
                * 4;
            (index, offset - added, visitor.assignments.contains(&offset))
        })
        .collect())
}

/// Direct temporal parameter casts can reject constants during Bind planning.
/// Collect from the real AST; column metadata cannot identify which parameter
/// a projection consumes, and conditional expressions must stay lazy.
fn direct_temporal_parameter_modifiers(
    sql: &str,
    time_target: bool,
) -> Result<Vec<(usize, isize, isize)>> {
    use astersql_parser_ast::{ExprKind, ExprNode, Node, SelectStmt, SqlDialect, Visitor};
    #[derive(Default)]
    struct Modifiers {
        casts: Vec<(usize, isize, isize)>,
        time_target: bool,
    }
    impl Visitor for Modifiers {
        fn enter(&mut self, node: &dyn Node) -> bool {
            if let Some(select) = node.as_any().downcast_ref::<SelectStmt>() {
                for field in &select.Fields.Fields {
                    let Some(mut expression) = field.Expr.as_ref() else {
                        continue;
                    };
                    while let ExprKind::Parentheses(inner) = &expression.Kind {
                        expression = inner;
                    }
                    if let ExprKind::Cast { Expr, Tp, .. } = &expression.Kind
                        && (if self.time_target {
                            Tp.GetType() == astersql_parser_mysql::r#type::TypeDuration
                                && Tp.PostgreSQLArrayElement().is_none()
                        } else {
                            (Tp.GetType() == astersql_parser_mysql::r#type::TypePgInterval
                                || Tp.PostgreSQLArrayElement()
                                    == Some(
                                        astersql_session::runtime::PostgreSQLArrayElement::Interval,
                                    ))
                                && (Tp.GetFlen() != -1 || Tp.GetDecimal() != -1)
                        })
                    {
                        let mut source: &ExprNode = Expr;
                        while let ExprKind::Parentheses(inner) = &source.Kind {
                            source = inner;
                        }
                        if let Some(index) = source.PostgreSQLParameterIndex()
                            && matches!(source.Kind, ExprKind::ParamMarker { .. })
                        {
                            self.casts.push((
                                usize::from(index) - 1,
                                Tp.GetFlen(),
                                Tp.GetDecimal(),
                            ));
                        }
                    }
                }
                // Do not eagerly inspect subqueries in conditional projections.
                return true;
            }
            false
        }
        fn leave(&mut self, _: &dyn Node) -> bool {
            true
        }
    }
    let (statements, _) = astersql_parser::Parser::with_dialect(SqlDialect::PostgreSQL)
        .ParseSQL(sql, &[])
        .map_err(|_| error("42601", "invalid interval parameter source"))?;
    let mut visitor = Modifiers {
        time_target,
        ..Default::default()
    };
    for statement in statements {
        statement.accept(&mut visitor);
    }
    Ok(visitor.casts)
}

fn question_mark_positions(sql: &str) -> Result<Vec<usize>> {
    let bytes = sql.as_bytes();
    let mut positions = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'\'' | b'"' | b'`') {
            let quote = bytes[i];
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    if bytes.get(i) == Some(&quote) {
                        i += 1;
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err(error("42601", "unterminated quoted SQL"));
            }
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            while i < bytes.len() && !bytes[i..].starts_with(b"*/") {
                i += 1;
            }
            if i == bytes.len() {
                return Err(error("42601", "unterminated SQL comment"));
            }
            i += 2;
        } else if bytes[i..].starts_with(b"--") || bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'?' {
            positions.push(i);
            i += 1;
        } else {
            i += 1;
        }
    }
    Ok(positions)
}

fn analysis_parameter_mapping(
    sql: &str,
    mapping: &[usize],
    omitted_span: Option<(usize, usize)>,
) -> Result<Vec<usize>> {
    let Some((start, end)) = omitted_span else {
        return Ok(mapping.to_vec());
    };
    let positions = question_mark_positions(sql)?;
    if start >= end || positions.len() != mapping.len() {
        return Err(error(
            "0A000",
            "invalid PostgreSQL conflict parameter mapping",
        ));
    }
    let prefix_count = positions.partition_point(|position| *position < start);
    let after_clause = positions.partition_point(|position| *position < end);
    let mut analysis_mapping = Vec::with_capacity(mapping.len() - (after_clause - prefix_count));
    analysis_mapping.extend_from_slice(&mapping[..prefix_count]);
    analysis_mapping.extend_from_slice(&mapping[after_clause..]);
    Ok(analysis_mapping)
}

// Private BinaryParam tags; these are never accepted as PostgreSQL wire OIDs or MySQL types.
pub(crate) const PG_FLOAT4_PARAMETER: u8 = 0xf0;
pub(crate) const PG_FLOAT4_ARRAY_PARAMETER: u8 = 0xf1;
pub(crate) const PG_FLOAT8_PARAMETER: u8 = 0xf2;
pub(crate) const PG_FLOAT8_ARRAY_PARAMETER: u8 = 0xf3;

pub(crate) fn parameter(oid: u32, value: Option<&[u8]>) -> Result<BinaryParam> {
    let Some(value) = value else {
        return Ok(BinaryParam {
            is_null: true,
            tp: if oid == 16 { 1 } else { 6 },
            ..BinaryParam::default()
        });
    };
    if oid == 1021 {
        let array = array_text(value, oid)?;
        return Ok(BinaryParam {
            tp: PG_FLOAT4_ARRAY_PARAMETER,
            value: array
                .to_binary()
                .map_err(|e| error(e.sqlstate().unwrap_or("XX000"), &e.to_string()))?,
            ..BinaryParam::default()
        });
    }
    if oid == 1022 {
        let array = array_text(value, oid)?;
        return Ok(BinaryParam {
            tp: PG_FLOAT8_ARRAY_PARAMETER,
            value: array
                .to_binary()
                .map_err(|e| error(e.sqlstate().unwrap_or("XX000"), &e.to_string()))?,
            ..BinaryParam::default()
        });
    }
    let text =
        std::str::from_utf8(value).map_err(|_| error("22021", "text parameter is not UTF-8"))?;
    if text.contains('\0') {
        return Err(error("22021", "text parameter contains NUL"));
    }
    let invalid = || error("22P02", "invalid text parameter value");
    let (tp, value) = match oid {
        1000 | 1001 | 1005 | 1007 | 1009 | 1014 | 1015 | 1182 | 1183 | 1115 | 1185 | 1187
        | 2951 | 199 | 3807 | 1016 | 1021 | 1022 | 1231 => (
            253,
            array_text(value, oid)?
                .to_text(b',')
                .map_err(|e| error(e.sqlstate().unwrap_or("XX000"), &e.to_string()))?
                .into_bytes(),
        ),
        16 => (
            1,
            vec![match text
                .trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'))
                .to_ascii_lowercase()
                .as_str()
            {
                "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" | "1" => 1,
                "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0" => 0,
                _ => return Err(invalid()),
            }],
        ),
        21 => (
            2,
            astersql_expression::pg_cast_int2(Some(text))
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .expect("non-null parameter")
                .to_le_bytes()
                .to_vec(),
        ),
        23 => (
            3,
            astersql_expression::pg_cast_int4(Some(text))
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .expect("non-null parameter")
                .to_le_bytes()
                .to_vec(),
        ),
        20 => (
            8,
            astersql_expression::pg_cast_int8(Some(text))
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .expect("non-null parameter")
                .to_le_bytes()
                .to_vec(),
        ),
        700 => (
            PG_FLOAT4_PARAMETER,
            astersql_expression::pg_cast_float4(Some(text))
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .expect("non-null parameter")
                .to_le_bytes()
                .to_vec(),
        ),
        701 => (
            PG_FLOAT8_PARAMETER,
            astersql_expression::pg_cast_float8(Some(text))
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .expect("non-null parameter")
                .to_le_bytes()
                .to_vec(),
        ),
        25 | 1043 | 1042 => (253, value.to_vec()),
        114 => (
            253,
            astersql_types::pg_json::PgJson::from_bytes(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .as_bytes()
                .to_vec(),
        ),
        3802 => (
            253,
            astersql_types::pg_jsonb::PgJsonb::from_bytes(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .as_bytes()
                .to_vec(),
        ),
        3904 => (
            253,
            astersql_types::pg_int4range::PgInt4Range::from_text_with(text, |bound| {
                astersql_expression::pg_cast_int4(Some(bound))
                    .map(|n| n.expect("non-null endpoint"))
                    .map_err(|e| astersql_types::pg_int4range::PgInt4RangeError {
                        state: e.sqlstate(),
                        message: e.to_string(),
                    })
            })
            .map_err(|e| error(e.state, &e.message))?
            .to_string()
            .into_bytes(),
        ),
        3906 => (
            253,
            text.parse::<astersql_types::pg_numrange::PgNumRange>()
                .map_err(|e| error(e.state, &e.message))?
                .to_string()
                .into_bytes(),
        ),
        2950 => (
            253,
            text.parse::<astersql_types::pg_uuid::PgUuid>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .to_string()
                .into_bytes(),
        ),
        1700 => {
            let numeric = text
                .parse::<astersql_types::pg_numeric::PgNumeric>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            // Text transport avoids the MySQL prepared DECIMAL capacity. The
            // prepared context retains OID1700 and inserts the numeric cast.
            (253, numeric.to_string().into_bytes())
        }
        17 => (
            252,
            astersql_types::pg_array::bytea_text_input(value).map_err(|e| error(e.0, e.1))?,
        ),
        1082 => (
            253,
            text.parse::<astersql_types::pg_temporal::PgDate>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .to_string()
                .into_bytes(),
        ),
        1083 => (
            253,
            text.parse::<astersql_types::pg_temporal::PgTime>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .to_string()
                .into_bytes(),
        ),
        1186 => (
            253,
            text.parse::<astersql_types::pg_temporal::PgInterval>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .to_string()
                .into_bytes(),
        ),
        1184 => (
            253,
            text.parse::<astersql_types::pg_temporal::PgTimestampTz>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .to_string()
                .into_bytes(),
        ),
        1114 => (
            253,
            text.parse::<astersql_types::pg_temporal::PgTimestamp>()
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?
                .to_string()
                .into_bytes(),
        ),
        _ => return Err(error("0A000", "unsupported text parameter OID")),
    };
    Ok(BinaryParam {
        tp,
        value,
        ..BinaryParam::default()
    })
}
/// Convert PG network order to the shared engine's existing parameter encoding.
pub(crate) fn binary_parameter(oid: u32, value: Option<&[u8]>) -> Result<BinaryParam> {
    let Some(value) = value else {
        return parameter(oid, None);
    };
    let invalid = || error("22P03", "invalid binary parameter");
    let (tp, bytes) = match oid {
        16 => match value {
            [] => {
                return Err(error(
                    "08P01",
                    "insufficient data left in boolean parameter",
                ));
            }
            [byte] => (1, vec![u8::from(*byte != 0)]),
            _ => return Err(invalid()),
        },
        21 => {
            if value.len() < 2 {
                return Err(error("08P01", "insufficient data left in int2 parameter"));
            }
            (
                2,
                i16::from_be_bytes(value.try_into().map_err(|_| invalid())?)
                    .to_le_bytes()
                    .to_vec(),
            )
        }
        23 => (
            3,
            i32::from_be_bytes(value.try_into().map_err(|_| invalid())?)
                .to_le_bytes()
                .to_vec(),
        ),
        20 => {
            if value.len() < 8 {
                return Err(error("08P01", "insufficient data left in int8 parameter"));
            }
            (
                8,
                i64::from_be_bytes(value.try_into().map_err(|_| invalid())?)
                    .to_le_bytes()
                    .to_vec(),
            )
        }
        700 => {
            let bits = astersql_types::pg_array::float4_binary_input(value)
                .map_err(|(state, message)| error(state, message))?;
            (PG_FLOAT4_PARAMETER, bits.to_le_bytes().to_vec())
        }
        701 => {
            let bits = astersql_types::pg_array::float8_binary_input(value)
                .map_err(|(state, message)| error(state, message))?;
            (PG_FLOAT8_PARAMETER, bits.to_le_bytes().to_vec())
        }
        1082 => {
            let date = astersql_types::pg_temporal::PgDate::from_binary(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            return parameter(1082, Some(date.to_string().as_bytes()));
        }
        1083 => {
            let time = astersql_types::pg_temporal::PgTime::from_binary(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            return parameter(1083, Some(time.to_string().as_bytes()));
        }
        1186 => {
            let interval = astersql_types::pg_temporal::PgInterval::from_binary(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            return parameter(1186, Some(interval.to_string().as_bytes()));
        }
        1184 => {
            let timestamp = astersql_types::pg_temporal::PgTimestampTz::from_binary(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            return parameter(1184, Some(timestamp.to_string().as_bytes()));
        }
        1114 => {
            let timestamp = astersql_types::pg_temporal::PgTimestamp::from_binary(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            return parameter(1114, Some(timestamp.to_string().as_bytes()));
        }
        3904 => {
            let range = astersql_types::pg_int4range::PgInt4Range::from_binary(value)
                .map_err(|e| error(e.state, &e.message))?;
            return parameter(3904, Some(range.to_string().as_bytes()));
        }
        3906 => {
            let range = astersql_types::pg_numrange::PgNumRange::from_binary(value)
                .map_err(|e| error(e.state, &e.message))?;
            return parameter(3906, Some(range.to_string().as_bytes()));
        }
        2950 => {
            // uuid_recv reads exactly 16 bytes, then Bind rejects leftovers.
            // Preserve textual byte order; UUIDs are not host-endian integers.
            if value.len() < 16 {
                return Err(error("08P01", "insufficient data left in UUID parameter"));
            }
            let bytes: [u8; 16] = value.try_into().map_err(|_| invalid())?;
            let uuid = astersql_types::pg_uuid::PgUuid::from_bytes(bytes);
            // The prepared statement's OID context supplies UUID identity through
            // the existing text argument bridge, including for typed NULLs.
            return parameter(2950, Some(uuid.to_string().as_bytes()));
        }
        1000 | 1001 | 1005 | 1007 | 1009 | 1014 | 1015 | 1182 | 1183 | 1115 | 1185 | 1187
        | 2951 | 199 | 3807 | 1016 | 1021 | 1022 | 1231 => {
            use astersql_types::pg_array::{PgArray, PgArrayBinaryError, PgArrayElement};
            let array = PgArray::from_binary_with(
                value,
                match oid {
                    1021 => 700,
                    1022 => 701,
                    1231 => 1700,
                    1001 => 17,
                    1005 => 21,
                    1182 => 1082,
                    1183 => 1083,
                    1115 => 1114,
                    1185 => 1184,
                    1187 => 1186,
                    2951 => 2950,
                    199 => 114,
                    3807 => 3802,
                    1016 => 20,
                    1000 => 16,
                    1009 => 25,
                    1015 => 1043,
                    1014 => 1042,
                    _ => 23,
                },
                -1,
                |payload, _| -> Result<PgArrayElement> {
                    if oid == 1021 {
                        let scalar = binary_parameter(700, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Float4(u32::from_le_bytes(
                            scalar.value.try_into().unwrap(),
                        )));
                    }
                    if oid == 1022 {
                        let scalar = binary_parameter(701, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Float8(u64::from_le_bytes(
                            scalar.value.try_into().unwrap(),
                        )));
                    }
                    if oid == 1231 {
                        let scalar = binary_parameter(1700, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Numeric(
                            std::str::from_utf8(&scalar.value).unwrap().parse().unwrap(),
                        ));
                    }
                    if oid == 1001 {
                        let scalar = binary_parameter(17, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Bytea(scalar.value));
                    }
                    if oid == 1183 {
                        let value = astersql_types::pg_temporal::PgTime::from_binary(payload)
                            .map_err(|e| (e.sqlstate(), e.to_string()))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Time(value));
                    }
                    if oid == 1115 {
                        let value = astersql_types::pg_temporal::PgTimestamp::from_binary(payload)
                            .map_err(|e| (e.sqlstate(), e.to_string()))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Timestamp(value));
                    }
                    if oid == 3807 {
                        let scalar = binary_parameter(3802, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Jsonb(
                            astersql_types::pg_jsonb::PgJsonb::from_bytes(&scalar.value)
                                .map_err(|e| (e.sqlstate(), e.to_string()))?,
                        ));
                    }
                    if oid == 199 {
                        let scalar = binary_parameter(114, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Json(
                            astersql_types::pg_json::PgJson::from_bytes(&scalar.value)
                                .map_err(|e| (e.sqlstate(), e.to_string()))?,
                        ));
                    }
                    if oid == 2951 {
                        let scalar = binary_parameter(2950, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Uuid(
                            std::str::from_utf8(&scalar.value).unwrap().parse().unwrap(),
                        ));
                    }
                    if oid == 1187 {
                        let value = astersql_types::pg_temporal::PgInterval::from_binary(payload)
                            .map_err(|e| (e.sqlstate(), e.to_string()))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Interval(value));
                    }
                    if oid == 1185 {
                        let value =
                            astersql_types::pg_temporal::PgTimestampTz::from_binary(payload)
                                .map_err(|e| (e.sqlstate(), e.to_string()))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Timestamptz(value));
                    }
                    if oid == 1182 {
                        let date = astersql_types::pg_temporal::PgDate::from_binary(payload)
                            .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Date(date));
                    }
                    if oid == 1016 {
                        let scalar = binary_parameter(20, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Int8(i64::from_le_bytes(
                            scalar.value.try_into().unwrap(),
                        )));
                    }
                    if oid == 1005 {
                        let scalar = binary_parameter(21, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Int2(i16::from_le_bytes(
                            scalar.value.try_into().unwrap(),
                        )));
                    }
                    if oid == 1000 {
                        let scalar = binary_parameter(16, Some(payload))?;
                        *payload = &[];
                        return Ok(PgArrayElement::Bool(scalar.value[0] != 0));
                    }
                    if matches!(oid, 1009 | 1014 | 1015) {
                        let scalar = binary_parameter(
                            match oid {
                                1014 => 1042,
                                1015 => 1043,
                                _ => 25,
                            },
                            Some(payload),
                        )?;
                        *payload = &[];
                        return Ok(PgArrayElement::Text(
                            String::from_utf8(scalar.value).unwrap(),
                        ));
                    }
                    let bytes = payload.get(..4).ok_or_else(|| {
                        error("08P01", "insufficient data left in integer array element")
                    })?;
                    let value = i32::from_be_bytes(bytes.try_into().unwrap());
                    *payload = &payload[4..];
                    Ok(PgArrayElement::Int4(value))
                },
            )
            .map_err(|failure| match &failure {
                PgArrayBinaryError::Element(e) => e.clone(),
                _ => error(failure.sqlstate().unwrap_or("XX000"), &failure.to_string()),
            })?;
            if oid == 1021 {
                return Ok(BinaryParam {
                    tp: PG_FLOAT4_ARRAY_PARAMETER,
                    value: array
                        .to_binary()
                        .map_err(|e| error(e.sqlstate().unwrap_or("XX000"), &e.to_string()))?,
                    ..BinaryParam::default()
                });
            }
            if oid == 1022 {
                return Ok(BinaryParam {
                    tp: PG_FLOAT8_ARRAY_PARAMETER,
                    value: array
                        .to_binary()
                        .map_err(|e| error(e.sqlstate().unwrap_or("XX000"), &e.to_string()))?,
                    ..BinaryParam::default()
                });
            }
            let text = array
                .to_text(b',')
                .map_err(|e| error(e.sqlstate().unwrap_or("XX000"), &e.to_string()))?;
            return Ok(BinaryParam {
                tp: 253,
                value: text.into_bytes(),
                ..BinaryParam::default()
            });
        }
        1700 => {
            let numeric = astersql_types::pg_numeric::PgNumeric::from_binary(value)
                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
            return parameter(1700, Some(numeric.to_string().as_bytes()));
        }
        17 => (252, value.to_vec()),
        3802 => {
            let Some((&version, document)) = value.split_first() else {
                return Err(error("08P01", "insufficient data left in JSONB parameter"));
            };
            if version != 1 {
                // PostgreSQL jsonb_recv reports unknown versions as internal errors.
                return Err(error(
                    "XX000",
                    &format!("unsupported jsonb version number {version}"),
                ));
            }
            return parameter(oid, Some(document));
        }
        // json_recv consumes the same JSON text as json_in, with no version byte.
        // The prepared OID context supplies JSON identity through the text bridge.
        114 | 25 | 1042 | 1043 => return parameter(oid, Some(value)),
        _ => return Err(error("0A000", "unsupported binary parameter OID")),
    };
    Ok(BinaryParam {
        tp,
        value: bytes,
        ..BinaryParam::default()
    })
}

fn catalog_parameter(oid: u32, value: Option<&[u8]>) -> Result<crate::pg_catalog_query::Expr> {
    use crate::pg_catalog_query::Expr;
    let Some(value) = value else {
        return Ok(Expr::Null);
    };
    if oid == 194 {
        // pg_node_tree_in/recv refuse external non-NULL values in PG18.
        // A legal tree is obtained from the typed catalog provider instead.
        return Err(error("0A000", "cannot accept a value of type pg_node_tree"));
    }
    if matches!(oid, 26 | 28) {
        let text =
            std::str::from_utf8(value).map_err(|_| error("22021", "OID parameter is not UTF-8"))?;
        if text.contains('\0') {
            return Err(error("22021", "OID parameter contains NUL"));
        }
        let number = text.trim().parse::<i128>().map_err(|cause| {
            if matches!(
                cause.kind(),
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow
            ) {
                error("22003", "OID parameter out of range")
            } else {
                error("22P02", "invalid OID parameter")
            }
        })?;
        // oidin also accepts the signed int4 spelling of an unsigned OID.
        // Restrict negatives to int4 before preserving their two's-complement bits.
        let number = if number < 0 {
            i32::try_from(number).map_err(|_| error("22003", "OID parameter out of range"))? as u32
        } else {
            u32::try_from(number).map_err(|_| error("22003", "OID parameter out of range"))?
        };
        return Ok(Expr::Integer(i64::from(number)));
    }
    if oid == 19 {
        // namein clips at NAMEDATALEN-1 bytes without splitting a UTF-8 codepoint.
        // Reuse the existing text decoder's UTF-8 and NUL validation.
        let parsed = parameter(25, Some(value))?;
        let mut name = String::from_utf8(parsed.value).expect("validated UTF-8 name");
        let mut length = name.len().min(63);
        while !name.is_char_boundary(length) {
            length -= 1;
        }
        name.truncate(length);
        return Ok(Expr::Text(name));
    }
    let parsed = parameter(oid, Some(value))?;
    Ok(match oid {
        16 => Expr::Boolean(parsed.value[0] != 0),
        21 => Expr::Integer(i64::from(i16::from_le_bytes(
            parsed.value.try_into().unwrap(),
        ))),
        23 => Expr::Integer(i64::from(i32::from_le_bytes(
            parsed.value.try_into().unwrap(),
        ))),
        20 => Expr::Integer(i64::from_le_bytes(parsed.value.try_into().unwrap())),
        25 | 1042 | 1043 => Expr::Text(String::from_utf8(parsed.value).unwrap()),
        _ => return Err(error("0A000", "unsupported catalog parameter OID")),
    })
}

fn catalog_binary_parameter(
    oid: u32,
    value: Option<&[u8]>,
) -> Result<crate::pg_catalog_query::Expr> {
    use crate::pg_catalog_query::Expr;
    let Some(value) = value else {
        return Ok(Expr::Null);
    };
    let invalid = || error("22P03", "invalid binary catalog parameter");
    // JDBC can bind a schema identifier as int4/int8 and cast it to oid in
    // SQL, or bind an oid directly. OIDs preserve the full unsigned range.
    Ok(match oid {
        26 | 28 => {
            if value.len() < 4 {
                return Err(error("08P01", "insufficient data left in OID parameter"));
            }
            Expr::Integer(i64::from(u32::from_be_bytes(
                value.try_into().map_err(|_| invalid())?,
            )))
        }
        20 => Expr::Integer(i64::from_be_bytes(value.try_into().map_err(|_| invalid())?)),
        23 => Expr::Integer(i64::from(i32::from_be_bytes(
            value.try_into().map_err(|_| invalid())?,
        ))),
        21 => Expr::Integer(i64::from(i16::from_be_bytes(
            value.try_into().map_err(|_| invalid())?,
        ))),
        16 => match value {
            [0] => Expr::Boolean(false),
            [1] => Expr::Boolean(true),
            _ => return Err(invalid()),
        },
        19 => {
            // namerecv refuses oversize identifiers instead of clipping them.
            let name = catalog_parameter(oid, Some(value))?;
            if value.len() >= 64 {
                return Err(error("42622", "identifier too long"));
            }
            return Ok(name);
        }
        25 | 194 | 1042 | 1043 => return catalog_parameter(oid, Some(value)),
        _ => return Err(error("0A000", "unsupported binary catalog parameter OID")),
    })
}

/// Capture physical relations after PG name binding, including relations used only
/// by predicates/joins. Output-column origins alone omit those dependencies.
fn relation_dependencies(
    sql: &str,
    context: &dyn TiDBContext,
) -> Option<Vec<(i64, serde_json::Value)>> {
    use astersql_parser_ast as ast;
    let snapshot = context.schema_snapshot()?;
    let (statements, _) = astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL)
        .ParseSQL(sql, &[])
        .ok()?;
    struct Relations {
        names: Vec<(String, String)>,
    }
    impl ast::Visitor for Relations {
        fn enter(&mut self, _: &dyn ast::Node) -> bool {
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
        fn enter_table_name(&mut self, table: &ast::TableName) -> bool {
            // pg_name qualifies physical relations; unqualified names here are
            // CTE references, whose underlying relations are visited separately.
            if !table.Schema.O.is_empty() {
                self.names
                    .push((table.Schema.O.clone(), table.Name.O.clone()));
            }
            false
        }
    }
    let mut relations = Relations { names: Vec::new() };
    for statement in statements {
        statement.accept(&mut relations);
    }
    let mut dependencies = Vec::new();
    for (database, name) in relations.names {
        let table = snapshot
            .ModelTableInfoByExactName(&astersql_infoschema::CiString::new(database), &name)
            .ok()?;
        // View definitions can hide transitive dependencies not present in
        // this AST. Keep the existing global invalidation for those statements.
        if table.IsView() {
            return None;
        }
        if !dependencies.iter().any(|(id, _)| *id == table.ID) {
            dependencies.push((table.ID, serde_json::to_value(table.as_ref()).ok()?));
        }
    }
    if dependencies.is_empty() {
        None
    } else {
        Some(dependencies)
    }
}

struct Statement {
    original_sql: String,
    path: Vec<String>,
    schema_version: Option<i64>,
    dependencies: Option<Vec<(i64, serde_json::Value)>>,
    catalog: Option<crate::pg_catalog::CatalogQuery>,
    session_query: Option<crate::pg_session::SessionQuery>,
    copy_statement: Option<crate::pg_copy::CopyStatement>,
    metadata: PreparedMetadata,
    oids: Vec<u32>,
    interval_modifiers: Vec<(usize, isize, isize)>,
    interval_time_parameters: Vec<(usize, isize, isize)>,
    mapping: Vec<usize>,
    command: Option<&'static str>,
    returning: bool,
    postgresql_conflict: Option<astersql_parser_ast::PostgreSQLConflictClause>,
}
impl Statement {
    fn has_engine_handle(&self) -> bool {
        self.catalog.is_none()
            && self.session_query.is_none()
            && self.copy_statement.is_none()
            && self.command.is_some()
    }
}
struct Portal {
    integer_parameters: bool,
    catalog: Option<crate::pg_catalog::CatalogQuery>,
    session_query: Option<crate::pg_session::SessionQuery>,
    copy_statement: Option<crate::pg_copy::CopyStatement>,
    copy_sql: Option<String>,
    statement_name: String,
    columns: Vec<crate::conn::ColumnInfo>,
    native_types: Vec<crate::conn::NativeType>,
    column_origins: Vec<Option<astersql_session::runtime::ConcreteColumnOrigin>>,
    statement: u32,
    args: Vec<BinaryParam>,
    description: Option<Vec<u8>>,
    formats: Vec<usize>,
    command: Option<&'static str>,
    returning: bool,
    postgresql_conflict: Option<astersql_parser_ast::PostgreSQLConflictClause>,
    stream: Option<QueryResult>,
    pending: VecDeque<Vec<crate::conn::Value>>,
    returned: usize,
    stream_failed: bool,
    messages: Option<Vec<(u8, Vec<u8>)>>,
    offset: usize,
    cumulative_output_bytes: usize,
    cumulative_truncated: bool,
    cumulative_failed: bool,
}
impl Portal {
    fn close_stream(&mut self) {
        self.pending.clear();
        if let Some(result) = self.stream.take() {
            if let Some(source) = &result.result_set {
                let _ = source.close();
            }
            if let Some(lifecycle) = &result.response_lifecycle {
                lifecycle.finish();
            }
        }
    }
}
impl Drop for Portal {
    fn drop(&mut self) {
        self.close_stream();
    }
}

/// Outcome of dispatching a frontend wire message through `Extended::handle`.
pub(crate) enum HandleOutcome {
    /// Message was handled by Extended protocol; continue reading next message.
    Handled,
    /// Message is Simple Query (`Q`); fall through to simple-query execution.
    SimpleQuery,
    /// Client sent Terminate (`X`) or disconnected during an interactive sub-protocol.
    Terminate,
}

enum ExecuteSendGuard {
    Copied(crate::pg_result::PgCopiedSliceGuard),
}

enum ExecuteSendPayload {
    /// Owned frame batch whose total wire size fits within the active pending-send
    /// chunk budget (preserves small-batch accounting semantics).
    Owned {
        portal_name: String,
        send_guard: ExecuteSendGuard,
        row_count: usize,
        has_binary_column: bool,
        source_rows_bytes: usize,
        encoded_messages_bytes: usize,
        copied_slice_bytes: usize,
        deferred_prefix_error: Option<Error>,
    },
    /// Zero-copy bounded-chunk streaming directly from `portal.messages[start..end]`,
    /// eliminating full-slice cloning when the page exceeds `max_pending_send_bytes_per_conn`.
    PortalSlice {
        portal_name: String,
        start: usize,
        end: usize,
        trailing_frame: Option<(u8, Vec<u8>)>,
        override_completion_body: Option<Vec<u8>>,
        clear_portals_after_send: bool,
        clear_portal_messages_after_send: bool,
        row_count: usize,
        has_binary_column: bool,
        source_rows_bytes: usize,
        encoded_messages_bytes: usize,
        deferred_prefix_error: Option<Error>,
    },
    /// Streaming portal (`portal.stream.is_some()`): pulls chunks from the live
    /// `ProtocolResultSet`, encodes rows into bounded pending-send chunks, and
    /// flushes directly to the socket under OS backpressure.
    StreamPortal {
        portal_name: String,
        limit: u32,
        prev_portal_result_bytes: usize,
        base_without_portal_result: usize,
        max_portal_cached_bytes_per_conn: usize,
        was_streaming: bool,
    },
}

struct ExecuteSendTelemetry {
    _active_query: crate::pg_result::PgActiveQueryGuard,
    query_started: std::time::Instant,
    exec_duration: std::time::Duration,
    encode_duration: std::time::Duration,
    payload: ExecuteSendPayload,
}

/// Active per-connection prepared-statement count and cache-byte budget
/// (defaults to `PG_FROZEN_ADMISSION_BUDGET_SPEC`, Task 22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgStatementBudget {
    pub(crate) max_statements_per_conn: usize,
    pub(crate) max_statement_cache_bytes_per_conn: usize,
}

impl Default for PgStatementBudget {
    fn default() -> Self {
        Self {
            max_statements_per_conn:
                crate::pg_conn::PG_FROZEN_ADMISSION_BUDGET_SPEC.max_statements_per_conn,
            max_statement_cache_bytes_per_conn: crate::pg_conn::PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_statement_cache_bytes_per_conn,
        }
    }
}

/// Active per-connection portal count and cached-byte budget
/// (defaults to `PG_FROZEN_ADMISSION_BUDGET_SPEC` / `PG_FROZEN_OUTPUT_BUDGET_SPEC`, Task 23).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgPortalBudget {
    pub(crate) max_portals_per_conn: usize,
    pub(crate) max_portal_cached_bytes_per_conn: usize,
}

impl Default for PgPortalBudget {
    fn default() -> Self {
        Self {
            max_portals_per_conn:
                crate::pg_conn::PG_FROZEN_ADMISSION_BUDGET_SPEC.max_portals_per_conn,
            max_portal_cached_bytes_per_conn: crate::pg_conn::PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_portal_cached_bytes_per_conn,
        }
    }
}

/// Active server-global combined prepared-statement + portal object cache byte
/// budget (defaults to `PG_FROZEN_ADMISSION_BUDGET_SPEC`, Task 24).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgGlobalObjectBudget {
    pub(crate) max_global_object_cache_bytes: usize,
}

impl Default for PgGlobalObjectBudget {
    fn default() -> Self {
        Self {
            max_global_object_cache_bytes: crate::pg_conn::PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_global_object_cache_bytes,
        }
    }
}

fn try_commit_portal_result_delta(
    object_tracker: &Arc<PgObjectResourceTracker>,
    result_tracker: &Arc<crate::pg_result::PgResultMaterializationTracker>,
    accounted_objects: &mut ExtendedObjectUsage,
    prev_portal_result_bytes: usize,
    new_portal_result_bytes: usize,
    was_streaming: bool,
    is_streaming: bool,
) -> bool {
    let mut next_usage = *accounted_objects;
    if !was_streaming && is_streaming {
        next_usage.streaming_portals = next_usage.streaming_portals.saturating_add(1);
    } else if was_streaming && !is_streaming {
        next_usage.streaming_portals = next_usage.streaming_portals.saturating_sub(1);
    }
    next_usage.portal_result_bytes = next_usage
        .portal_result_bytes
        .saturating_sub(prev_portal_result_bytes)
        .saturating_add(new_portal_result_bytes);
    next_usage.portal_cached_bytes = next_usage
        .portal_cached_bytes
        .saturating_sub(prev_portal_result_bytes)
        .saturating_add(new_portal_result_bytes);
    if !object_tracker.try_apply_delta(*accounted_objects, next_usage) {
        return false;
    }
    let previous_portal_bytes = accounted_objects.portal_cached_bytes;
    *accounted_objects = next_usage;
    result_tracker
        .apply_portal_cached_delta(previous_portal_bytes, next_usage.portal_cached_bytes);
    true
}

/// Point-in-time snapshot of server-wide PostgreSQL extended-protocol object accounting.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgObjectAccountingSnapshot {
    pub(crate) active_statements: usize,
    pub(crate) active_retired_statements: usize,
    pub(crate) active_portals: usize,
    pub(crate) active_streaming_portals: usize,
    pub(crate) active_statement_bytes: usize,
    pub(crate) active_portal_cached_bytes: usize,
    pub(crate) active_portal_arg_bytes: usize,
    pub(crate) active_portal_result_bytes: usize,
    pub(crate) active_total_object_bytes: usize,
    pub(crate) peak_statements: usize,
    pub(crate) peak_retired_statements: usize,
    pub(crate) peak_portals: usize,
    pub(crate) peak_streaming_portals: usize,
    pub(crate) peak_statement_bytes: usize,
    pub(crate) peak_portal_cached_bytes: usize,
    pub(crate) peak_portal_arg_bytes: usize,
    pub(crate) peak_portal_result_bytes: usize,
    pub(crate) peak_total_object_bytes: usize,
    pub(crate) peak_conn_statements: usize,
    pub(crate) peak_conn_statement_bytes: usize,
    pub(crate) peak_conn_portals: usize,
    pub(crate) peak_conn_portal_cached_bytes: usize,
    pub(crate) total_rejected_statement_count_budget: u64,
    pub(crate) total_rejected_statement_cache_bytes_budget: u64,
    pub(crate) total_rejected_portal_count_budget: u64,
    pub(crate) total_rejected_portal_cached_bytes_budget: u64,
    pub(crate) total_rejected_global_object_cache_bytes_budget: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ExtendedObjectUsage {
    statements: usize,
    retired_statements: usize,
    portals: usize,
    streaming_portals: usize,
    statement_bytes: usize,
    portal_cached_bytes: usize,
    portal_arg_bytes: usize,
    portal_result_bytes: usize,
}

#[derive(Default)]
struct PgObjectResourceState {
    active_statements: usize,
    active_retired_statements: usize,
    active_portals: usize,
    active_streaming_portals: usize,
    active_statement_bytes: usize,
    active_portal_cached_bytes: usize,
    active_portal_arg_bytes: usize,
    active_portal_result_bytes: usize,
    peak_statements: usize,
    peak_retired_statements: usize,
    peak_portals: usize,
    peak_streaming_portals: usize,
    peak_statement_bytes: usize,
    peak_portal_cached_bytes: usize,
    peak_portal_arg_bytes: usize,
    peak_portal_result_bytes: usize,
    peak_total_object_bytes: usize,
    peak_conn_statements: usize,
    peak_conn_statement_bytes: usize,
    peak_conn_portals: usize,
    peak_conn_portal_cached_bytes: usize,
    total_rejected_statement_count_budget: u64,
    total_rejected_statement_cache_bytes_budget: u64,
    total_rejected_portal_count_budget: u64,
    total_rejected_portal_cached_bytes_budget: u64,
    total_rejected_global_object_cache_bytes_budget: u64,
}

/// Server-scoped symmetric accountant for PostgreSQL extended-protocol
/// prepared statements, portals, streaming portals, and cached portal frames.
#[derive(Default)]
pub(crate) struct PgObjectResourceTracker {
    state: Mutex<PgObjectResourceState>,
    #[cfg(test)]
    statement_budget_override: Mutex<Option<PgStatementBudget>>,
    #[cfg(test)]
    portal_budget_override: Mutex<Option<PgPortalBudget>>,
    #[cfg(test)]
    global_object_budget_override: Mutex<Option<PgGlobalObjectBudget>>,
}

impl PgObjectResourceTracker {
    pub(crate) fn statement_budget(&self) -> PgStatementBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .statement_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgStatementBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_statement_budget_for_test(&self, budget: Option<PgStatementBudget>) {
        *self
            .statement_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn portal_budget(&self) -> PgPortalBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .portal_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgPortalBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_portal_budget_for_test(&self, budget: Option<PgPortalBudget>) {
        *self
            .portal_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn global_object_budget(&self) -> PgGlobalObjectBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .global_object_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgGlobalObjectBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_global_object_budget_for_test(&self, budget: Option<PgGlobalObjectBudget>) {
        *self
            .global_object_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn precheck_global_object_cache_bytes(&self, additional_bytes: usize) -> bool {
        if additional_bytes == 0 {
            return true;
        }
        let max_global = self.global_object_budget().max_global_object_cache_bytes;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_total = state
            .active_statement_bytes
            .saturating_add(state.active_portal_cached_bytes);
        if active_total.saturating_add(additional_bytes) > max_global {
            state.total_rejected_global_object_cache_bytes_budget = state
                .total_rejected_global_object_cache_bytes_budget
                .saturating_add(1);
            return false;
        }
        true
    }

    pub(crate) fn record_statement_count_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_statement_count_budget = state
            .total_rejected_statement_count_budget
            .saturating_add(1);
    }

    pub(crate) fn record_statement_cache_bytes_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_statement_cache_bytes_budget = state
            .total_rejected_statement_cache_bytes_budget
            .saturating_add(1);
    }

    pub(crate) fn record_portal_count_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_portal_count_budget =
            state.total_rejected_portal_count_budget.saturating_add(1);
    }

    pub(crate) fn record_portal_cached_bytes_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_portal_cached_bytes_budget = state
            .total_rejected_portal_cached_bytes_budget
            .saturating_add(1);
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> PgObjectAccountingSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_total_object_bytes = state
            .active_statement_bytes
            .saturating_add(state.active_portal_cached_bytes);
        PgObjectAccountingSnapshot {
            active_statements: state.active_statements,
            active_retired_statements: state.active_retired_statements,
            active_portals: state.active_portals,
            active_streaming_portals: state.active_streaming_portals,
            active_statement_bytes: state.active_statement_bytes,
            active_portal_cached_bytes: state.active_portal_cached_bytes,
            active_portal_arg_bytes: state.active_portal_arg_bytes,
            active_portal_result_bytes: state.active_portal_result_bytes,
            active_total_object_bytes,
            peak_statements: state.peak_statements,
            peak_retired_statements: state.peak_retired_statements,
            peak_portals: state.peak_portals,
            peak_streaming_portals: state.peak_streaming_portals,
            peak_statement_bytes: state.peak_statement_bytes,
            peak_portal_cached_bytes: state.peak_portal_cached_bytes,
            peak_portal_arg_bytes: state.peak_portal_arg_bytes,
            peak_portal_result_bytes: state.peak_portal_result_bytes,
            peak_total_object_bytes: state.peak_total_object_bytes,
            peak_conn_statements: state.peak_conn_statements,
            peak_conn_statement_bytes: state.peak_conn_statement_bytes,
            peak_conn_portals: state.peak_conn_portals,
            peak_conn_portal_cached_bytes: state.peak_conn_portal_cached_bytes,
            total_rejected_statement_count_budget: state.total_rejected_statement_count_budget,
            total_rejected_statement_cache_bytes_budget: state
                .total_rejected_statement_cache_bytes_budget,
            total_rejected_portal_count_budget: state.total_rejected_portal_count_budget,
            total_rejected_portal_cached_bytes_budget: state
                .total_rejected_portal_cached_bytes_budget,
            total_rejected_global_object_cache_bytes_budget: state
                .total_rejected_global_object_cache_bytes_budget,
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_peaks_for_test(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_statements = state.active_statements;
        state.peak_retired_statements = state.active_retired_statements;
        state.peak_portals = state.active_portals;
        state.peak_streaming_portals = state.active_streaming_portals;
        state.peak_statement_bytes = state.active_statement_bytes;
        state.peak_portal_cached_bytes = state.active_portal_cached_bytes;
        state.peak_portal_arg_bytes = state.active_portal_arg_bytes;
        state.peak_portal_result_bytes = state.active_portal_result_bytes;
        state.peak_total_object_bytes = state
            .active_statement_bytes
            .saturating_add(state.active_portal_cached_bytes);
        state.peak_conn_statements = 0;
        state.peak_conn_statement_bytes = 0;
        state.peak_conn_portals = 0;
        state.peak_conn_portal_cached_bytes = 0;
        state.total_rejected_statement_count_budget = 0;
        state.total_rejected_statement_cache_bytes_budget = 0;
        state.total_rejected_portal_count_budget = 0;
        state.total_rejected_portal_cached_bytes_budget = 0;
        state.total_rejected_global_object_cache_bytes_budget = 0;
    }

    fn apply_delta_locked(
        state: &mut PgObjectResourceState,
        previous: ExtendedObjectUsage,
        current: ExtendedObjectUsage,
    ) {
        state.active_statements = state
            .active_statements
            .saturating_sub(previous.statements)
            .saturating_add(current.statements);
        state.active_retired_statements = state
            .active_retired_statements
            .saturating_sub(previous.retired_statements)
            .saturating_add(current.retired_statements);
        state.active_portals = state
            .active_portals
            .saturating_sub(previous.portals)
            .saturating_add(current.portals);
        state.active_streaming_portals = state
            .active_streaming_portals
            .saturating_sub(previous.streaming_portals)
            .saturating_add(current.streaming_portals);
        state.active_statement_bytes = state
            .active_statement_bytes
            .saturating_sub(previous.statement_bytes)
            .saturating_add(current.statement_bytes);
        state.active_portal_cached_bytes = state
            .active_portal_cached_bytes
            .saturating_sub(previous.portal_cached_bytes)
            .saturating_add(current.portal_cached_bytes);
        state.active_portal_arg_bytes = state
            .active_portal_arg_bytes
            .saturating_sub(previous.portal_arg_bytes)
            .saturating_add(current.portal_arg_bytes);
        state.active_portal_result_bytes = state
            .active_portal_result_bytes
            .saturating_sub(previous.portal_result_bytes)
            .saturating_add(current.portal_result_bytes);
        state.peak_statements = state.peak_statements.max(state.active_statements);
        state.peak_retired_statements = state
            .peak_retired_statements
            .max(state.active_retired_statements);
        state.peak_portals = state.peak_portals.max(state.active_portals);
        state.peak_streaming_portals = state
            .peak_streaming_portals
            .max(state.active_streaming_portals);
        state.peak_statement_bytes = state.peak_statement_bytes.max(state.active_statement_bytes);
        state.peak_portal_cached_bytes = state
            .peak_portal_cached_bytes
            .max(state.active_portal_cached_bytes);
        state.peak_portal_arg_bytes = state
            .peak_portal_arg_bytes
            .max(state.active_portal_arg_bytes);
        state.peak_portal_result_bytes = state
            .peak_portal_result_bytes
            .max(state.active_portal_result_bytes);
        let active_total = state
            .active_statement_bytes
            .saturating_add(state.active_portal_cached_bytes);
        state.peak_total_object_bytes = state.peak_total_object_bytes.max(active_total);
        state.peak_conn_statements = state.peak_conn_statements.max(current.statements);
        state.peak_conn_statement_bytes = state
            .peak_conn_statement_bytes
            .max(current.statement_bytes);
        state.peak_conn_portals = state.peak_conn_portals.max(current.portals);
        state.peak_conn_portal_cached_bytes = state
            .peak_conn_portal_cached_bytes
            .max(current.portal_cached_bytes);
    }

    fn apply_delta(&self, previous: ExtendedObjectUsage, current: ExtendedObjectUsage) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::apply_delta_locked(&mut state, previous, current);
    }

    fn try_apply_delta(&self, previous: ExtendedObjectUsage, current: ExtendedObjectUsage) -> bool {
        let prev_conn_total = previous
            .statement_bytes
            .saturating_add(previous.portal_cached_bytes);
        let next_conn_total = current
            .statement_bytes
            .saturating_add(current.portal_cached_bytes);
        let max_global = self.global_object_budget().max_global_object_cache_bytes;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_total = state
            .active_statement_bytes
            .saturating_add(state.active_portal_cached_bytes);
        let next_global_total = active_total
            .saturating_sub(prev_conn_total)
            .saturating_add(next_conn_total);
        if next_conn_total > prev_conn_total && next_global_total > max_global {
            state.total_rejected_global_object_cache_bytes_budget = state
                .total_rejected_global_object_cache_bytes_budget
                .saturating_add(1);
            return false;
        }
        Self::apply_delta_locked(&mut state, previous, current);
        true
    }
}

fn portal_arg_bytes(portal: &Portal) -> usize {
    portal
        .args
        .iter()
        .map(|arg| arg.value.len())
        .fold(0usize, usize::saturating_add)
}

fn portal_pending_bytes(pending: &VecDeque<Vec<crate::conn::Value>>) -> usize {
    pending
        .iter()
        .map(|row| {
            row.iter()
                .map(crate::pg_result::value_memory_bytes)
                .fold(0usize, usize::saturating_add)
        })
        .fold(0usize, usize::saturating_add)
}

fn portal_messages_bytes(messages: &[(u8, Vec<u8>)]) -> usize {
    crate::pg_result::encoded_messages_memory_bytes(messages)
}

fn portal_result_bytes(portal: &Portal) -> usize {
    let msg_bytes = portal
        .messages
        .as_ref()
        .map_or(0, |msgs| portal_messages_bytes(msgs));
    let pending_bytes = portal_pending_bytes(&portal.pending);
    msg_bytes.saturating_add(pending_bytes)
}

fn portal_cache_bytes(name: &str, portal: &Portal) -> usize {
    let desc_bytes = portal.description.as_ref().map_or(0, Vec::len);
    name.len()
        .saturating_add(portal.statement_name.len())
        .saturating_add(desc_bytes)
        .saturating_add(portal_arg_bytes(portal))
        .saturating_add(portal_result_bytes(portal))
}

fn statement_cache_bytes(name: &str, stmt: &Statement) -> usize {
    let path_bytes = stmt
        .path
        .iter()
        .map(String::len)
        .fold(0usize, usize::saturating_add);
    let col_meta_bytes = stmt
        .metadata
        .columns
        .iter()
        .map(|col| {
            col.schema
                .len()
                .saturating_add(col.table.len())
                .saturating_add(col.org_table.len())
                .saturating_add(col.name.len())
                .saturating_add(col.org_name.len())
                .saturating_add(col.default_value.as_ref().map_or(0, Vec::len))
        })
        .fold(0usize, usize::saturating_add);
    name.len()
        .saturating_add(stmt.original_sql.len())
        .saturating_add(path_bytes)
        .saturating_add(stmt.oids.len().saturating_mul(std::mem::size_of::<u32>()))
        .saturating_add(
            stmt.mapping
                .len()
                .saturating_mul(std::mem::size_of::<usize>()),
        )
        .saturating_add(col_meta_bytes)
}

#[derive(Default)]
pub(crate) struct Extended {
    startup_epoch_micros: u128,
    pub(crate) session: crate::pg_session::PgSession,
    statements: HashMap<String, Statement>,
    portals: HashMap<String, Portal>,
    failed: bool,
    // Own only transactions started by extended DML. Explicit BEGIN remains
    // controlled by the client, including across Sync and failed segments.
    implicit_transaction: bool,
    // A bound portal pins its engine plan across Statement reanalysis.
    retired_statements: Vec<u32>,
    copy_in_tracker: Arc<crate::pg_copy::CopyInResourceTracker>,
    copy_out_tracker: Arc<crate::pg_copy::CopyOutResourceTracker>,
    object_tracker: Arc<PgObjectResourceTracker>,
    result_tracker: Arc<crate::pg_result::PgResultMaterializationTracker>,
    admission_tracker: Arc<crate::pg_conn::PgAdmissionInputTracker>,
    accounted_objects: ExtendedObjectUsage,
}
impl Drop for Extended {
    fn drop(&mut self) {
        self.portals.clear();
        self.statements.clear();
        self.retired_statements.clear();
        self.sync_object_accounting();
    }
}
impl Extended {
    pub(crate) fn new(startup_epoch_micros: u128) -> Self {
        let mut extended = Self::default();
        extended.startup_epoch_micros = startup_epoch_micros;
        extended
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.failed
    }

    pub(crate) fn has_pending_implicit_commit(&self) -> bool {
        !self.failed && self.implicit_transaction
    }

    pub(crate) fn portal_allows_alive_probe(&self, execute_body: &[u8]) -> bool {
        let Some(nul) = execute_body.iter().position(|&b| b == 0) else {
            return false;
        };
        let Ok(name) = std::str::from_utf8(&execute_body[..nul]) else {
            return false;
        };
        self.portals.get(name).is_some_and(|portal| {
            matches!(
                portal.command,
                Some("SELECT" | "INSERT" | "UPDATE" | "DELETE")
            ) || portal
                .copy_statement
                .as_ref()
                .is_some_and(|stmt| stmt.direction == crate::pg_copy::CopyDirection::To)
        })
    }

    pub(crate) fn enter_failed_state(&mut self, context: &Arc<dyn TiDBContext>) {
        self.failed = true;
        self.session.record_error(context.as_ref());
        self.collect_retired(context);
        self.sync_object_accounting();
    }

    pub(crate) fn abort_implicit_transaction_for_error(&mut self, context: &Arc<dyn TiDBContext>) {
        if self.implicit_transaction {
            self.portals.clear();
            context.finish_query_cancellation();
            let _ = transaction_control(context, "ROLLBACK");
            self.implicit_transaction = false;
            self.session
                .record_success(Some("ROLLBACK"), context.as_ref());
        } else {
            self.session.record_error(context.as_ref());
        }
        self.clear_portals_if_idle(context);
        self.sync_object_accounting();
    }

    pub(crate) fn with_copy_in_tracker(
        mut self,
        tracker: Arc<crate::pg_copy::CopyInResourceTracker>,
    ) -> Self {
        self.copy_in_tracker = tracker;
        self
    }

    pub(crate) fn with_copy_out_tracker(
        mut self,
        tracker: Arc<crate::pg_copy::CopyOutResourceTracker>,
    ) -> Self {
        self.copy_out_tracker = tracker;
        self
    }

    pub(crate) fn with_object_tracker(mut self, tracker: Arc<PgObjectResourceTracker>) -> Self {
        self.object_tracker = tracker;
        self
    }

    pub(crate) fn with_result_tracker(
        mut self,
        tracker: Arc<crate::pg_result::PgResultMaterializationTracker>,
    ) -> Self {
        self.result_tracker = tracker;
        self
    }

    pub(crate) fn with_admission_tracker(
        mut self,
        tracker: Arc<crate::pg_conn::PgAdmissionInputTracker>,
    ) -> Self {
        self.admission_tracker = tracker;
        self
    }

    fn current_statement_cache_bytes(&self) -> usize {
        self.statements
            .iter()
            .map(|(name, stmt)| statement_cache_bytes(name, stmt))
            .fold(0usize, usize::saturating_add)
    }

    fn current_portal_cached_bytes(&self) -> usize {
        self.portals
            .iter()
            .map(|(name, portal)| portal_cache_bytes(name, portal))
            .fold(0usize, usize::saturating_add)
    }

    fn current_object_usage(&self) -> ExtendedObjectUsage {
        let statement_bytes = self.current_statement_cache_bytes();
        let mut streaming_portals = 0usize;
        let mut portal_cached_bytes = 0usize;
        let mut portal_arg_bytes_total = 0usize;
        let mut portal_result_bytes_total = 0usize;
        for (name, portal) in &self.portals {
            if portal.stream.is_some() {
                streaming_portals += 1;
            }
            let arg_bytes = portal_arg_bytes(portal);
            let result_bytes = portal_result_bytes(portal);
            let entry_bytes = portal_cache_bytes(name, portal);
            portal_arg_bytes_total = portal_arg_bytes_total.saturating_add(arg_bytes);
            portal_result_bytes_total = portal_result_bytes_total.saturating_add(result_bytes);
            portal_cached_bytes = portal_cached_bytes.saturating_add(entry_bytes);
        }
        ExtendedObjectUsage {
            statements: self.statements.len(),
            retired_statements: self.retired_statements.len(),
            portals: self.portals.len(),
            streaming_portals,
            statement_bytes,
            portal_cached_bytes,
            portal_arg_bytes: portal_arg_bytes_total,
            portal_result_bytes: portal_result_bytes_total,
        }
    }

    fn sync_object_accounting(&mut self) {
        let current = self.current_object_usage();
        if current != self.accounted_objects {
            let previous_portal_bytes = self.accounted_objects.portal_cached_bytes;
            self.object_tracker
                .apply_delta(self.accounted_objects, current);
            self.result_tracker
                .apply_portal_cached_delta(previous_portal_bytes, current.portal_cached_bytes);
            self.accounted_objects = current;
        }
    }

    fn try_commit_object_usage(&mut self, next_usage: ExtendedObjectUsage) -> bool {
        if !self
            .object_tracker
            .try_apply_delta(self.accounted_objects, next_usage)
        {
            return false;
        }
        let previous_portal_bytes = self.accounted_objects.portal_cached_bytes;
        self.accounted_objects = next_usage;
        self.result_tracker
            .apply_portal_cached_delta(previous_portal_bytes, next_usage.portal_cached_bytes);
        true
    }

    /// SQL DEALLOCATE names the same connection-owned objects as protocol Close.
    pub(crate) fn deallocate_query(
        &mut self,
        sql: &str,
        context: &Arc<dyn TiDBContext>,
    ) -> Option<Result<()>> {
        use crate::pg_catalog_query::{Token, lex};
        let mut tokens = lex(sql).ok()?;
        if tokens.last() == Some(&Token::Symbol(';')) {
            tokens.pop();
        }
        if !matches!(tokens.first(), Some(Token::Word(word)) if word == "deallocate") {
            return None;
        }
        let mut index = 1;
        if matches!(tokens.get(index), Some(Token::Word(word)) if word == "prepare") {
            index += 1;
        }
        if tokens.len() != index + 1 {
            return None;
        }
        let name = match &tokens[index] {
            // ALL is a separate SQL form, outside this named-object bridge.
            Token::Word(name) if name == "all" => return None,
            Token::Word(name) | Token::Quoted(name) => name,
            _ => return None,
        };
        let result = (|| {
            self.session
                .check_transaction_command(Some("DEALLOCATE"), context.as_ref())?;
            let statement = self
                .statements
                .remove(name)
                .ok_or_else(|| error("26000", "prepared statement does not exist"))?;
            if statement.has_engine_handle() {
                if self
                    .portals
                    .values()
                    .any(|portal| portal.statement == statement.metadata.statement_id)
                {
                    // Bound portals already pin the analyzed plan, as on reanalysis.
                    self.retired_statements
                        .push(statement.metadata.statement_id);
                } else {
                    context
                        .close_prepared_statement(statement.metadata.statement_id)
                        .map_err(engine)?;
                }
            }
            Ok(())
        })();
        self.sync_object_accounting();
        Some(result)
    }

    pub(crate) fn clear_portals_if_idle(&mut self, context: &Arc<dyn TiDBContext>) {
        if !context.in_transaction() {
            self.portals.clear();
            self.collect_retired(context);
            self.sync_object_accounting();
        }
    }

    pub(crate) fn reset_unnamed(&mut self, context: &Arc<dyn TiDBContext>) {
        if let Some(statement) = self.statements.remove("") {
            self.portals.retain(|_, p| !p.statement_name.is_empty());
            if statement.has_engine_handle() {
                let _ = context.close_prepared_statement(statement.metadata.statement_id);
            }
        }
        self.portals.remove("");
        self.collect_retired(context);
        self.sync_object_accounting();
    }
    pub(crate) fn handle(
        &mut self,
        tag: u8,
        body: &[u8],
        socket: &mut PgTransport,
        context: &Arc<dyn TiDBContext>,
        cancel: Option<&CancellationToken>,
        shutdown: Option<&std::sync::atomic::AtomicBool>,
        execute: impl FnOnce(
            u32,
            &[BinaryParam],
            Option<crate::pg_catalog::CatalogQuery>,
        ) -> io::Result<crate::conn::ConnResult<QueryResult>>,
    ) -> io::Result<HandleOutcome> {
        let outcome = (|| -> io::Result<HandleOutcome> {
        if self.failed && tag != b'S' {
            return Ok(HandleOutcome::Handled);
        }
        if !matches!(tag, b'P' | b'B' | b'D' | b'E' | b'C' | b'S' | b'H') {
            if tag == b'Q' {
                return Ok(HandleOutcome::SimpleQuery);
            }
            self.failed = true;
            self.session.record_error(context.as_ref());
            if matches!(tag, b'c' | b'f' | b'd') {
                write_error(
                    socket,
                    "ERROR",
                    "08P01",
                    "unexpected COPY message outside COPY IN",
                )?;
            } else {
                write_error(socket, "ERROR", "0A000", "unsupported frontend command")?;
            }
            return Ok(HandleOutcome::Handled);
        }
        if tag == b'S' {
            if !body.is_empty() {
                self.failed = true;
                self.session.record_error(context.as_ref());
                write_error(socket, "ERROR", "08P01", "Sync must be empty")?;
                return Ok(HandleOutcome::Handled);
            }
            if self.implicit_transaction {
                // Portals/streams cannot outlive the transaction they used.
                self.portals.clear();
                let command = if self.failed { "ROLLBACK" } else { "COMMIT" };
                let outcome = transaction_control(context, command);
                self.implicit_transaction = false;
                if let Err((state, message)) = outcome {
                    // A failed owned commit must not leave this connection's
                    // uncommitted writes for a subsequent command to publish.
                    // Clear any active query cancellation first so the internal
                    // cleanup ROLLBACK itself is never rejected as interrupted.
                    context.finish_query_cancellation();
                    let _ = transaction_control(context, "ROLLBACK");
                    self.session
                        .record_success(Some("ROLLBACK"), context.as_ref());
                    for (tag, body) in self.session.take_parameter_statuses() {
                        write_message(socket, tag, &body)?;
                    }
                    write_error(socket, "ERROR", state, &message)?;
                } else {
                    self.session.record_success(Some(command), context.as_ref());
                    for (tag, body) in self.session.take_parameter_statuses() {
                        write_message(socket, tag, &body)?;
                    }
                }
            }
            self.failed = false;
            self.clear_portals_if_idle(context);
            self.sync_object_accounting();
            for (tag, body) in self.session.take_parameter_statuses() {
                write_message(socket, tag, &body)?;
            }
            write_message(
                socket,
                b'Z',
                &[self.session.transaction_status(context.as_ref())],
            )?;
            return Ok(HandleOutcome::Handled);
        }
        if self.failed {
            return Ok(HandleOutcome::Handled);
        }
        self.session.relation_error_position = None;
        self.session.function_error_hint = None;
        self.session.error_detail = None;
        if tag == b'E' {
            if let Some(outcome) =
                self.try_execute_copy_portal(body, socket, context, cancel, shutdown)?
            {
                self.collect_retired(context);
                return Ok(outcome);
            }
        }
        // PostgreSQL sends ParameterDescription before revalidating the result
        // descriptor. Its parameter contract survives a later analysis error.
        if tag == b'D' {
            let mut reader = Reader { bytes: body };
            if reader.take(1).ok() == Some(b"S".as_slice()) {
                if let Ok(name) = reader.string() {
                    if reader.end().is_ok() {
                        if let Some(statement) = self.statements.get(&name) {
                            let mut parameters =
                                (statement.oids.len() as i16).to_be_bytes().to_vec();
                            for oid in &statement.oids {
                                parameters.extend_from_slice(&oid.to_be_bytes());
                            }
                            write_message(socket, b't', &parameters)?;
                        }
                    }
                }
            }
        }
        let mut execute_telemetry: Option<ExecuteSendTelemetry> = None;
        match self.process(tag, body, context, cancel, &mut execute_telemetry, execute) {
            Ok(messages) => {
                self.collect_retired(context);
                self.sync_object_accounting();
                if let Some(telemetry) = execute_telemetry {
                    if shutdown
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        || !socket.is_peer_alive()
                    {
                        drop(telemetry);
                        socket.mark_framing_broken();
                        return Ok(HandleOutcome::Terminate);
                    }
                    self.write_execute_telemetry(
                        socket,
                        context,
                        cancel,
                        shutdown,
                        messages,
                        telemetry,
                    )?;
                } else {
                    let max_frame_bytes = self
                        .result_tracker
                        .output_bounds_budget()
                        .max_output_frame_bytes;
                    for (tag, body) in messages {
                        if let Err(error) = crate::pg_conn::write_message_with_max_frame_bytes(
                            socket,
                            tag,
                            &body,
                            max_frame_bytes,
                        ) {
                            socket.mark_framing_broken();
                            return Err(error);
                        }
                    }
                }
            }
            Err((state, message)) => {
                drop(execute_telemetry);
                self.failed = true;
                self.session.record_error(context.as_ref());
                self.collect_retired(context);
                self.sync_object_accounting();
                if tag == b'E' && !socket.is_peer_alive() {
                    socket.mark_framing_broken();
                    return Ok(HandleOutcome::Terminate);
                }
                let original_sql = if state == "54000" {
                    None
                } else if tag == b'P' {
                    let mut reader = Reader { bytes: body };
                    reader.string().and_then(|_| reader.string()).ok()
                } else if tag == b'B' || tag == b'D' {
                    let mut reader = Reader { bytes: body };
                    let name = if tag == b'B' {
                        reader.string().and_then(|_| reader.string()).ok()
                    } else if reader.take(1).ok() == Some(b"S".as_slice()) {
                        reader.string().ok()
                    } else {
                        None
                    };
                    name.and_then(|name| self.statements.get(&name).map(|s| s.original_sql.clone()))
                } else {
                    None
                };
                if let Some(detail) = self.session.error_detail {
                    crate::pg_conn::write_function_error_with_severity(
                        socket,
                        "ERROR",
                        state,
                        &message,
                        self.session.relation_error_position,
                        self.session.function_error_hint,
                        Some(detail),
                    )?;
                } else if let Some(hint) = self.session.function_error_hint {
                    crate::pg_conn::write_function_error(
                        socket,
                        state,
                        &message,
                        self.session.relation_error_position,
                        Some(hint),
                    )?;
                } else if let Some(sql) = original_sql {
                    crate::pg_conn::write_sql_error(
                        socket,
                        state,
                        &message,
                        &sql,
                        self.session.relation_error_position,
                    )?;
                } else {
                    write_error(socket, "ERROR", state, &message)?;
                }
            }
        }
        self.collect_retired(context);
        Ok(HandleOutcome::Handled)
        })();
        self.sync_object_accounting();
        outcome
    }

    /// Execute an uncompleted COPY IN or COPY OUT portal interactively over `socket`.
    /// Returns `Ok(None)` for non-COPY portals, malformed Execute frames, or
    /// already-completed COPY portals (falling through to `process`).
    fn try_execute_copy_portal(
        &mut self,
        body: &[u8],
        socket: &mut PgTransport,
        context: &Arc<dyn TiDBContext>,
        cancel: Option<&CancellationToken>,
        shutdown: Option<&std::sync::atomic::AtomicBool>,
    ) -> io::Result<Option<HandleOutcome>> {
        let mut reader = Reader { bytes: body };
        let Ok(name) = reader.string() else {
            return Ok(None);
        };
        let Ok(limit) = reader.u32() else {
            return Ok(None);
        };
        if reader.end().is_err() || limit > i32::MAX as u32 {
            return Ok(None);
        }
        let Some((copy_stmt, copy_sql)) = self.portals.get(&name).and_then(|portal| {
            if portal.messages.is_some() {
                return None;
            }
            portal
                .copy_statement
                .clone()
                .map(|stmt| (stmt, portal.copy_sql.clone().unwrap_or_default()))
        }) else {
            return Ok(None);
        };

        if let Err((state, message)) =
            self.session
                .check_session_transaction_command(Some("COPY"), None, context.as_ref())
        {
            self.failed = true;
            self.session.record_error(context.as_ref());
            write_error(socket, "ERROR", state, &message)?;
            return Ok(Some(HandleOutcome::Handled));
        }

        if shutdown.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Ok(Some(HandleOutcome::Terminate));
        }

        let fallback_cancel = CancellationToken::new();
        let cancel_token = cancel.unwrap_or(&fallback_cancel);
        if cancel_token.is_cancelled() {
            self.failed = true;
            self.session.record_error(context.as_ref());
            write_error(
                socket,
                "ERROR",
                "57014",
                "canceling statement due to user request",
            )?;
            return Ok(Some(HandleOutcome::Handled));
        }

        if copy_stmt.direction == crate::pg_copy::CopyDirection::From && !context.in_transaction() {
            if let Err((state, message)) = transaction_control(context, "BEGIN") {
                self.failed = true;
                self.session.record_error(context.as_ref());
                write_error(socket, "ERROR", state, &message)?;
                return Ok(Some(HandleOutcome::Handled));
            }
            self.implicit_transaction = true;
            self.session.record_success(Some("BEGIN"), context.as_ref());
        }

        let outcome = match copy_stmt.direction {
            crate::pg_copy::CopyDirection::From => crate::pg_copy::execute_copy_in(
                socket,
                &copy_sql,
                &copy_stmt,
                context.as_ref(),
                &mut self.session,
                cancel_token,
                shutdown,
                &self.copy_in_tracker,
            )?,
            crate::pg_copy::CopyDirection::To => crate::pg_copy::execute_copy_out(
                socket,
                &copy_sql,
                &copy_stmt,
                context.as_ref(),
                &mut self.session,
                cancel_token,
                shutdown,
                self.startup_epoch_micros,
                &self.copy_out_tracker,
            )?,
        };
        match outcome {
            crate::pg_copy::CopyExecutionOutcome::Completed { copied_rows } => {
                self.session.record_success(Some("COPY"), context.as_ref());
                if let Some(portal) = self.portals.get_mut(&name) {
                    let complete = format!("COPY {copied_rows}\0").into_bytes();
                    portal.messages = Some(vec![(b'C', complete)]);
                    portal.offset = 1;
                }
                context.finish_protocol_response(std::time::Duration::ZERO);
                Ok(Some(HandleOutcome::Handled))
            }
            crate::pg_copy::CopyExecutionOutcome::Failed { .. } => {
                self.failed = true;
                self.session.record_error(context.as_ref());
                context.finish_protocol_response(std::time::Duration::ZERO);
                Ok(Some(HandleOutcome::Handled))
            }
            crate::pg_copy::CopyExecutionOutcome::Terminate => {
                Ok(Some(HandleOutcome::Terminate))
            }
        }
    }
    fn prepare(
        &mut self,
        sql: String,
        mut oids: Vec<u32>,
        context: &Arc<dyn TiDBContext>,
    ) -> Result<Statement> {
        let count = oids.len();
        let supplied_oids = oids.clone();
        let mut parameter_contract = Vec::new();
        let original_sql = sql.clone();
        let path = self
            .session
            .effective_explicit_path(context.as_ref())
            .map_err(engine)?;
        let session_query = crate::pg_session::SessionQuery::parse(&sql)?;
        if session_query.is_none() {
            match crate::pg_sql::parse_copy_directive(&sql) {
                Ok(Some(directive)) => {
                    if matches!(directive, crate::pg_copy::CopyDirective::Copy(_)) {
                        self.session
                            .check_transaction_command(Some("COPY"), context.as_ref())?;
                    }
                    let copy_stmt = match crate::pg_copy::validate_extended_copy_open(&directive) {
                        Ok(stmt) => stmt.clone(),
                        Err(copy_error) => {
                            self.session.relation_error_position =
                                copy_error.pg_position(&original_sql);
                            return Err(copy_error.into_parse_error());
                        }
                    };
                    if count > 0 {
                        return Err(error("08P01", "too many parameter OIDs"));
                    }
                    return Ok(Statement {
                        interval_modifiers: Vec::new(),
                        interval_time_parameters: Vec::new(),
                        original_sql,
                        path,
                        dependencies: None,
                        schema_version: context
                            .schema_snapshot()
                            .map(|schema| schema.SchemaMetaVersion()),
                        session_query: None,
                        catalog: None,
                        copy_statement: Some(copy_stmt),
                        metadata: PreparedMetadata {
                            execution_native_types: Vec::new(),
                            catalog_column_origins: Vec::new(),
                            column_origins: Vec::new(),
                            parameter_cast_oids: Vec::new(),
                            statement_id: 0,
                            parameter_count: 0,
                            columns: Vec::new(),
                            native_types: Vec::new(),
                        },
                        oids: Vec::new(),
                        mapping: Vec::new(),
                        command: Some("COPY"),
                        returning: false,
                        postgresql_conflict: None,
                    });
                }
                Ok(None) => {}
                Err(copy_error) => {
                    self.session.relation_error_position = copy_error.pg_position(&original_sql);
                    return Err(copy_error.into_parse_error());
                }
            }
        }
        // A literal regclass is resolved during Parse, without executing the
        // sequence function or consuming its connection-local cache.
        if let Some(crate::pg_session::SessionQuery::Sequence(command, _)) = &session_query {
            use astersql_session::runtime::PgSequenceCommand;
            if let PgSequenceCommand::Value {
                schema,
                name: Some(name),
                ..
            }
            | PgSequenceCommand::Set {
                schema,
                name: Some(name),
                ..
            } = command
                && let Some(result) = context.pg_bind_relation(schema.clone(), name.clone(), false)
            {
                result.map_err(engine)?;
            }
        }

        let catalog = if session_query.is_some() {
            None
        } else {
            crate::pg_catalog::CatalogQuery::parse_session_with_types(
                &sql,
                context.as_ref(),
                &self.session,
                &oids,
            )?
        };
        let mut dependencies = None;
        let (sql, mapping) = if catalog.is_some() || session_query.is_some() {
            (sql, Vec::new())
        } else {
            let sql = crate::pg_name::adapt(&sql, context.as_ref(), &mut self.session)?;
            dependencies = relation_dependencies(&sql, context.as_ref());
            let sql = crate::pg_sql::adapt_with_session(&sql, context.as_ref(), &self.session)?;
            let (engine_sql, mapping) = markers(&sql)?;
            if !mapping.is_empty() {
                parameter_contract = indexed_parameter_contract(&original_sql)?;
            }
            let identities = parameter_contract
                .iter()
                .map(|(index, _, _)| *index)
                .collect::<Vec<_>>();
            if mapping != identities {
                return Err(error(
                    "XX000",
                    "PostgreSQL parameter source identity mismatch",
                ));
            }
            (engine_sql, identities)
        };
        let sql = if catalog.is_some() || session_query.is_some() {
            std::borrow::Cow::Borrowed(sql.as_str())
        } else {
            crate::pg_result::adapt_session_query(&sql, self.startup_epoch_micros)?
        };
        let n = catalog.as_ref().map_or_else(
            || mapping.iter().max().map_or(0, |n| n + 1),
            |query| query.parameter_oids().len(),
        );
        if n > self.admission_tracker.input_budget().max_bind_param_count {
            self.admission_tracker
                .record_bind_param_count_budget_rejection();
            return Err(error(
                "54000",
                "parameter count exceeds maximum parameter budget",
            ));
        }
        if let Some(query) = &catalog {
            oids = query.parameter_oids().to_vec();
        }
        if count > n {
            // Preserve SQL syntax diagnostics before checking unused OIDs. For
            // example TIMESTAMP(-1) fails grammar, not the Parse frame shape.
            // Reuse command analysis on the original PG SQL, before adaptation.
            crate::pg_result::prepare_command(&original_sql)?;
            return Err(error("08P01", "too many parameter OIDs"));
        }
        oids.resize(n, 0);
        for oid in &oids {
            if catalog.is_none()
                && !matches!(
                    *oid,
                    0 | 16
                        | 17
                        | 20
                        | 21
                        | 23
                        | 25
                        | 114
                        | 700
                        | 701
                        | 1042
                        | 1043
                        | 1082
                        | 1083
                        | 1114
                        | 1184
                        | 1186
                        | 1700
                        | 3904
                        | 3906
                        | 2950
                        | 3802
                        | 1005
                        | 1001
                        | 1021
                        | 1022
                        | 1231
                        | 1182
                        | 1183
                        | 1115
                        | 1185
                        | 1187
                        | 2951
                        | 199
                        | 3807
                        | 1016
                        | 1000
                        | 1007
                        | 1009
                        | 1014
                        | 1015
                )
            {
                return Err(error("0A000", "unsupported text parameter OID"));
            }
        }
        let (command, returning, postgresql_conflict, analysis_sql) =
            if let Some(query) = &session_query {
                (Some(query.command()), false, None, None)
            } else if catalog.is_some() {
                (Some("SELECT"), false, None, None)
            } else {
                let plan = crate::pg_result::prepare_command(&sql)?;
                (
                    plan.command,
                    plan.returning,
                    plan.postgresql_conflict,
                    plan.analysis_sql,
                )
            };
        let analysis_mapping = analysis_parameter_mapping(
            &sql,
            &mapping,
            postgresql_conflict
                .as_ref()
                .filter(|conflict| !crate::pg_result::supported_conflict_action(conflict))
                .map(|conflict| conflict.SourceSpan),
        )?;
        let analysis_occurrences = analysis_parameter_mapping(
            &sql,
            &(0..mapping.len()).collect::<Vec<_>>(),
            postgresql_conflict
                .as_ref()
                .filter(|conflict| !crate::pg_result::supported_conflict_action(conflict))
                .map(|conflict| conflict.SourceSpan),
        )?;
        if command.is_none() {
            return Ok(Statement {
                interval_modifiers: Vec::new(),
                interval_time_parameters: Vec::new(),
                original_sql,
                path,
                dependencies,
                schema_version: context
                    .schema_snapshot()
                    .map(|schema| schema.SchemaMetaVersion()),
                session_query: None,
                catalog: None,
                copy_statement: None,
                metadata: PreparedMetadata {
                    execution_native_types: Vec::new(),
                    catalog_column_origins: Vec::new(),
                    column_origins: Vec::new(),
                    parameter_cast_oids: Vec::new(),
                    statement_id: 0,
                    parameter_count: 0,
                    columns: Vec::new(),
                    native_types: Vec::new(),
                },
                oids: Vec::new(),
                mapping: Vec::new(),
                command: None,
                returning: false,
                postgresql_conflict: None,
            });
        }
        self.session.check_session_transaction_command(
            command,
            session_query.as_ref(),
            context.as_ref(),
        )?;
        if postgresql_conflict.is_some() {
            conflict_plan(&original_sql, context.as_ref(), false)?;
        }
        let metadata = if let Some(query) = &session_query {
            query.metadata()
        } else if let Some(catalog) = &catalog {
            catalog.metadata()
        } else {
            // Supported conflict statements must retain their action in the
            // engine prepared handle; stripped SQL is description-only.
            let analysis_sql = if postgresql_conflict
                .as_ref()
                .is_some_and(crate::pg_result::supported_conflict_action)
            {
                sql.as_ref()
            } else {
                analysis_sql.as_deref().unwrap_or(&sql)
            };
            context
                .prepare_statement_with_parameter_types(
                    analysis_sql,
                    &analysis_mapping
                        .iter()
                        .map(|index| oids[*index])
                        .collect::<Vec<_>>(),
                    &CancellationToken::new(),
                )
                .map_err(|error| {
                    self.session.error_detail = crate::pg_conn::temporal_error_detail(&error);
                    self.session.function_error_hint = crate::pg_conn::temporal_error_hint(&error);
                    if let crate::conn::ConnError::PgFunction(function) = &error {
                        self.session.function_error_hint = function.hint;
                        self.session.error_detail = function.detail;
                        self.session.relation_error_position =
                            function.position.and_then(|offset| {
                                analysis_sql
                                    .get(..offset)
                                    .map(|prefix| prefix.chars().count() + 1)
                            });
                    }
                    if let crate::conn::ConnError::PgArray(array) = &error {
                        self.session.relation_error_position = array.position.and_then(|offset| {
                            analysis_sql
                                .get(..offset)
                                .map(|prefix| prefix.chars().count() + 1)
                        });
                    }
                    engine(error)
                })?
        };
        if catalog.is_none() && metadata.parameter_count != analysis_mapping.len() {
            if catalog.is_none() && session_query.is_none() {
                let _ = context.close_prepared_statement(metadata.statement_id);
            }
            return Err(error("0A000", "engine parameter count mismatch"));
        }
        let mut constraints = analysis_mapping
            .iter()
            .zip(&analysis_occurrences)
            .zip(&metadata.parameter_cast_oids)
            .collect::<Vec<_>>();
        // PostgreSQL transforms explicit expressions before coercing DML
        // targets. Establish cast source identities first, then require every
        // direct assignment of the same indexed parameter to agree.
        constraints.sort_by_key(|((_, occurrence), _)| {
            parameter_contract
                .get(**occurrence)
                .is_some_and(|(_, _, assignment)| *assignment)
        });
        for ((index, occurrence), oid) in constraints {
            if oids[*index] == 0 {
                oids[*index] = *oid;
            } else if *oid != 0
                && oids[*index] != *oid
                && supplied_oids.get(*index).copied().unwrap_or(0) == 0
                && let Some((_, offset, true)) = parameter_contract.get(*occurrence)
            {
                let _ = context.close_prepared_statement(metadata.statement_id);
                self.session.relation_error_position = original_sql
                    .get(..*offset)
                    .map(|prefix| prefix.chars().count() + 1);
                return Err(error("42P08", "inconsistent types deduced for parameter"));
            }
        }
        if oids.contains(&0) {
            if catalog.is_none() && session_query.is_none() {
                let _ = context.close_prepared_statement(metadata.statement_id);
            }
            return Err(error("42P18", "could not determine data type of parameter"));
        }
        let interval_modifiers =
            if catalog.is_none() && oids.iter().any(|oid| matches!(oid, 1186 | 1187)) {
                direct_temporal_parameter_modifiers(&original_sql, false)?
            } else {
                Vec::new()
            };
        let interval_time_parameters = if catalog.is_none() && oids.contains(&1186) {
            direct_temporal_parameter_modifiers(&original_sql, true)?
        } else {
            Vec::new()
        };
        Ok(Statement {
            interval_modifiers,
            interval_time_parameters,
            original_sql,
            path,
            dependencies,
            schema_version: context
                .schema_snapshot()
                .map(|schema| schema.SchemaMetaVersion()),
            session_query,
            catalog,
            copy_statement: None,
            metadata,
            oids,
            mapping,
            command,
            returning,
            postgresql_conflict,
        })
    }
    fn collect_retired(&mut self, context: &Arc<dyn TiDBContext>) {
        self.retired_statements.retain(|id| {
            if self.portals.values().any(|portal| portal.statement == *id) {
                true
            } else {
                let _ = context.close_prepared_statement(*id);
                false
            }
        });
    }

    fn reanalyze(&mut self, name: &str, context: &Arc<dyn TiDBContext>) -> Result<()> {
        let statement = self
            .statements
            .get(name)
            .ok_or_else(|| error("26000", "unknown prepared statement"))?;
        if statement.command.is_none() {
            return Ok(());
        }
        let path = self
            .session
            .effective_explicit_path(context.as_ref())
            .map_err(engine)?;
        // DDL can invalidate a fixed result even when name resolution is unchanged.
        // Reuse the canonical catalog generation rather than deriving types from rows.
        let schema_version = context
            .schema_snapshot()
            .map(|schema| schema.SchemaMetaVersion());
        if statement.path == path {
            if statement.schema_version == schema_version {
                return Ok(());
            }
            if let (Some(dependencies), Some(snapshot)) =
                (&statement.dependencies, context.schema_snapshot())
                && dependencies.iter().all(|(id, definition)| {
                    snapshot
                        .TableByID(*id)
                        .and_then(|table| table.0.model_meta.clone())
                        .and_then(|table| serde_json::to_value(table.as_ref()).ok())
                        .as_ref()
                        == Some(definition)
                })
            {
                // A new earlier same-name relation does not invalidate the
                // analyzed relation. Re-resolve only on path/dependency changes.
                self.statements.get_mut(name).unwrap().schema_version = schema_version;
                return Ok(());
            }
        }
        let original_sql = statement.original_sql.clone();
        let oids = statement.oids.clone();
        let previous_shape =
            result_shape(&statement.metadata, statement.command.unwrap_or("SELECT"))?;
        let replacement = self.prepare(original_sql, oids, context)?;
        if result_shape(
            &replacement.metadata,
            replacement.command.unwrap_or("SELECT"),
        )? != previous_shape
        {
            if replacement.has_engine_handle() {
                let _ = context.close_prepared_statement(replacement.metadata.statement_id);
            }
            return Err(error("0A000", "cached plan must not change result type"));
        }
        let statement_budget = self.object_tracker.statement_budget();
        let previous_bytes = self
            .statements
            .get(name)
            .map_or(0, |prev| statement_cache_bytes(name, prev));
        let next_statement_bytes = self
            .current_statement_cache_bytes()
            .saturating_sub(previous_bytes)
            .saturating_add(statement_cache_bytes(name, &replacement));
        if next_statement_bytes > statement_budget.max_statement_cache_bytes_per_conn {
            if replacement.has_engine_handle() {
                let _ = context.close_prepared_statement(replacement.metadata.statement_id);
            }
            self.object_tracker
                .record_statement_cache_bytes_budget_rejection();
            return Err(error(
                "54000",
                "prepared statement cache exceeds maximum byte budget",
            ));
        }
        let previous_has_engine_handle = self
            .statements
            .get(name)
            .is_some_and(Statement::has_engine_handle);
        let mut next_usage = self.current_object_usage();
        next_usage.statement_bytes = next_statement_bytes;
        if previous_has_engine_handle {
            next_usage.retired_statements = next_usage.retired_statements.saturating_add(1);
        }
        if !self.try_commit_object_usage(next_usage) {
            if replacement.has_engine_handle() {
                let _ = context.close_prepared_statement(replacement.metadata.statement_id);
            }
            return Err(error(
                "54000",
                "global object cache exceeds maximum byte budget",
            ));
        }
        let previous = self
            .statements
            .insert(name.to_owned(), replacement)
            .unwrap();
        if previous.has_engine_handle() {
            self.retired_statements.push(previous.metadata.statement_id);
        }
        self.collect_retired(context);
        self.sync_object_accounting();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_execute_telemetry(
        &mut self,
        socket: &mut PgTransport,
        context: &Arc<dyn TiDBContext>,
        cancel: Option<&CancellationToken>,
        shutdown: Option<&std::sync::atomic::AtomicBool>,
        messages: Vec<(u8, Vec<u8>)>,
        telemetry: ExecuteSendTelemetry,
    ) -> io::Result<()> {
        let ExecuteSendTelemetry {
            _active_query,
            query_started,
            exec_duration,
            encode_duration,
            payload,
        } = telemetry;
        let output_budget = self.result_tracker.output_bounds_budget();
        let max_frame_bytes = output_budget.max_output_frame_bytes;
        let pending_budget = self.result_tracker.pending_send_budget();
        let effective_chunk_limit = pending_budget.effective_chunk_limit();

        match payload {
            ExecuteSendPayload::Owned {
                portal_name,
                mut send_guard,
                row_count,
                has_binary_column,
                source_rows_bytes,
                encoded_messages_bytes,
                copied_slice_bytes,
                deferred_prefix_error,
            } => {
                let send_deadline =
                    std::time::Instant::now() + self.result_tracker.total_send_deadline();
                if let Err(error) = socket.begin_response_send(send_deadline) {
                    if crate::pg_transport::is_total_send_deadline_error(&error) {
                        self.result_tracker.record_send_deadline_abort();
                    } else {
                        self.result_tracker.record_output_write_failure();
                    }
                    drop(send_guard);
                    if let Some(portal) = self.portals.get_mut(&portal_name) {
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        portal.close_stream();
                    }
                    drop(_active_query);
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    socket.mark_framing_broken();
                    return Err(error);
                }
                let mut send_scope = crate::pg_transport::PgResponseSendScope::new(socket);
                let mut pending_guard = crate::pg_result::PgPendingSendGuard::new_with_deadline(
                    &self.result_tracker,
                    send_deadline,
                );
                let send_started = std::time::Instant::now();
                let mut first_data_row_offset: Option<u64> = None;
                let mut wire_bytes_sent: usize = 0;
                let mut idx = 0usize;
                let mut chunk_index = 0usize;
                let mut pending_error: Option<Error> = None;
                let mut io_error: Option<io::Error> = None;
                'send: while idx < messages.len() {
                    let mut chunk_end = idx;
                    let mut chunk_bytes = 0usize;
                    while chunk_end < messages.len() {
                        let frame_bytes =
                            crate::pg_result::encoded_message_wire_bytes(&messages[chunk_end].1);
                        if chunk_end > idx
                            && chunk_bytes.saturating_add(frame_bytes) > effective_chunk_limit
                        {
                            break;
                        }
                        chunk_bytes = chunk_bytes.saturating_add(frame_bytes);
                        chunk_end += 1;
                    }
                    if chunk_index > 0 {
                        pending_guard.record_backpressure_flush();
                    }
                    let load_res = match &mut send_guard {
                        ExecuteSendGuard::Copied(guard) => {
                            pending_guard.transfer_partial_from_copied(
                                guard,
                                chunk_bytes,
                                pending_budget,
                                cancel,
                                shutdown,
                            )
                        }
                    };
                    if let Err(err) = load_res {
                        if crate::pg_result::is_send_cancelled_error(&err) {
                            pending_error = Some((
                                "57014",
                                "Query execution was interrupted".to_owned(),
                            ));
                            break 'send;
                        }
                        if err.kind() == io::ErrorKind::InvalidData {
                            pending_error = Some((
                                crate::pg_result::encoding_sqlstate(&err),
                                err.to_string(),
                            ));
                            break 'send;
                        }
                        io_error = Some(err);
                        break 'send;
                    }
                    for (tag, body) in &messages[idx..chunk_end] {
                        let frame_bytes = match pending_guard.write_observed_frame(
                            send_scope.transport(),
                            *tag,
                            body,
                            max_frame_bytes,
                            true,
                            cancel,
                            shutdown,
                        ) {
                            Ok(bytes) => bytes,
                            Err(error) => {
                                if crate::pg_result::is_send_cancelled_error(&error) {
                                    pending_error = Some((
                                        "57014",
                                        "Query execution was interrupted".to_owned(),
                                    ));
                                } else {
                                    io_error = Some(error);
                                }
                                break 'send;
                            }
                        };
                        wire_bytes_sent = wire_bytes_sent.saturating_add(frame_bytes);
                        if *tag == b'D' && first_data_row_offset.is_none() {
                            first_data_row_offset = Some(
                                query_started
                                    .elapsed()
                                    .as_nanos()
                                    .min(u64::MAX as u128) as u64,
                            );
                        }
                    }
                    idx = chunk_end;
                    chunk_index += 1;
                }
                let blocked_send_events = pending_guard.blocked_send_events();
                let max_frame_write_nanos = pending_guard.max_frame_write_nanos();
                let peak_pending_send_bytes = pending_guard.peak_pending_send_bytes();
                let pending_send_backpressure_flushes = pending_guard.backpressure_flushes();
                drop(pending_guard);
                drop(send_guard);
                drop(send_scope);
                let send_duration = send_started.elapsed();
                if let Some(error) = io_error {
                    if let Some(portal) = self.portals.get_mut(&portal_name) {
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        portal.close_stream();
                    }
                    drop(_active_query);
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    socket.mark_framing_broken();
                    return Err(error);
                }
                if pending_error.is_some()
                    && let Some(portal) = self.portals.get_mut(&portal_name)
                {
                    portal.cumulative_failed = true;
                    portal.stream_failed = true;
                    portal.messages = None;
                    portal.offset = 0;
                    portal.close_stream();
                }
                if let Some((state, message)) = pending_error.or(deferred_prefix_error) {
                    drop(_active_query);
                    self.failed = true;
                    self.session.record_error(context.as_ref());
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    if shutdown
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        || !socket.is_peer_alive()
                    {
                        socket.mark_framing_broken();
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer disconnected during PostgreSQL extended send",
                        ));
                    }
                    write_error(socket, "ERROR", state, &message)?;
                } else {
                    self.result_tracker
                        .record_completion(crate::pg_result::PgQueryCompletionRecord {
                            is_extended: true,
                            row_count,
                            has_binary_column,
                            exec_duration,
                            encode_duration,
                            send_duration,
                            first_data_row_send_offset_nanos: first_data_row_offset,
                            source_rows_bytes,
                            encoded_messages_bytes,
                            copied_slice_bytes,
                            wire_bytes_sent,
                            blocked_send_events,
                            max_frame_write_nanos,
                            peak_pending_send_bytes,
                            pending_send_backpressure_flushes,
                        });
                    drop(_active_query);
                }
                Ok(())
            }
            ExecuteSendPayload::PortalSlice {
                portal_name,
                start,
                end,
                trailing_frame,
                override_completion_body,
                clear_portals_after_send,
                clear_portal_messages_after_send,
                row_count,
                has_binary_column,
                source_rows_bytes,
                encoded_messages_bytes,
                deferred_prefix_error,
            } => {
                let send_deadline =
                    std::time::Instant::now() + self.result_tracker.total_send_deadline();
                if let Err(error) = socket.begin_response_send(send_deadline) {
                    if crate::pg_transport::is_total_send_deadline_error(&error) {
                        self.result_tracker.record_send_deadline_abort();
                    } else {
                        self.result_tracker.record_output_write_failure();
                    }
                    if let Some(portal) = self.portals.get_mut(&portal_name) {
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        portal.close_stream();
                    }
                    drop(_active_query);
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    socket.mark_framing_broken();
                    return Err(error);
                }
                let mut send_scope = crate::pg_transport::PgResponseSendScope::new(socket);
                let mut pending_guard = crate::pg_result::PgPendingSendGuard::new_with_deadline(
                    &self.result_tracker,
                    send_deadline,
                );
                let send_started = std::time::Instant::now();
                let mut first_data_row_offset: Option<u64> = None;
                let mut wire_bytes_sent: usize = 0;
                let mut pending_error: Option<Error> = None;
                let mut io_error: Option<io::Error> = None;
                {
                    let portal_messages = self
                        .portals
                        .get(&portal_name)
                        .and_then(|portal| portal.messages.as_deref())
                        .unwrap_or(&[]);
                    let slice = portal_messages.get(start..end).unwrap_or(&[]);
                    let total_frames = slice.len() + usize::from(trailing_frame.is_some());
                    let frame_at = |index: usize| -> (u8, &[u8]) {
                        if index < slice.len() {
                            let (tag, body) = &slice[index];
                            if *tag == b'C'
                                && let Some(override_body) = override_completion_body.as_deref()
                            {
                                (*tag, override_body)
                            } else {
                                (*tag, body.as_slice())
                            }
                        } else {
                            let (tag, body) = trailing_frame
                                .as_ref()
                                .expect("trailing frame within total_frames");
                            if *tag == b'C'
                                && let Some(override_body) = override_completion_body.as_deref()
                            {
                                (*tag, override_body)
                            } else {
                                (*tag, body.as_slice())
                            }
                        }
                    };
                    let mut idx = 0usize;
                    let mut chunk_index = 0usize;
                    'send: while idx < total_frames {
                        let mut chunk_end = idx;
                        let mut chunk_bytes = 0usize;
                        while chunk_end < total_frames {
                            let (_, body) = frame_at(chunk_end);
                            let frame_bytes = crate::pg_result::encoded_message_wire_bytes(body);
                            if chunk_end > idx
                                && chunk_bytes.saturating_add(frame_bytes) > effective_chunk_limit
                            {
                                break;
                            }
                            chunk_bytes = chunk_bytes.saturating_add(frame_bytes);
                            chunk_end += 1;
                        }
                        if chunk_index > 0 {
                            pending_guard.record_backpressure_flush();
                        }
                        if let Err(err) = pending_guard.load_direct_chunk(
                            chunk_bytes,
                            pending_budget,
                            cancel,
                            shutdown,
                        ) {
                            if crate::pg_result::is_send_cancelled_error(&err) {
                                pending_error = Some((
                                    "57014",
                                    "Query execution was interrupted".to_owned(),
                                ));
                                break 'send;
                            }
                            if err.kind() == io::ErrorKind::InvalidData {
                                pending_error = Some((
                                    crate::pg_result::encoding_sqlstate(&err),
                                    err.to_string(),
                                ));
                                break 'send;
                            }
                            io_error = Some(err);
                            break 'send;
                        }
                        for frame_idx in idx..chunk_end {
                            let (tag, body) = frame_at(frame_idx);
                            let frame_bytes = match pending_guard.write_observed_frame(
                                send_scope.transport(),
                                tag,
                                body,
                                max_frame_bytes,
                                true,
                                cancel,
                                shutdown,
                            ) {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    if crate::pg_result::is_send_cancelled_error(&error) {
                                        pending_error = Some((
                                            "57014",
                                            "Query execution was interrupted".to_owned(),
                                        ));
                                    } else {
                                        io_error = Some(error);
                                    }
                                    break 'send;
                                }
                            };
                            wire_bytes_sent = wire_bytes_sent.saturating_add(frame_bytes);
                            if tag == b'D' && first_data_row_offset.is_none() {
                                first_data_row_offset = Some(
                                    query_started
                                        .elapsed()
                                        .as_nanos()
                                        .min(u64::MAX as u128) as u64,
                                );
                            }
                        }
                        idx = chunk_end;
                        chunk_index += 1;
                    }
                }
                let blocked_send_events = pending_guard.blocked_send_events();
                let max_frame_write_nanos = pending_guard.max_frame_write_nanos();
                let peak_pending_send_bytes = pending_guard.peak_pending_send_bytes();
                let pending_send_backpressure_flushes = pending_guard.backpressure_flushes();
                drop(pending_guard);
                drop(send_scope);
                let send_duration = send_started.elapsed();
                if let Some(error) = io_error {
                    if let Some(portal) = self.portals.get_mut(&portal_name) {
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        portal.close_stream();
                    }
                    drop(_active_query);
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    socket.mark_framing_broken();
                    return Err(error);
                }
                if clear_portal_messages_after_send || pending_error.is_some() {
                    if let Some(portal) = self.portals.get_mut(&portal_name) {
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        portal.close_stream();
                    }
                } else if clear_portals_after_send {
                    self.clear_portals_if_idle(context);
                }
                if let Some((state, message)) = pending_error.or(deferred_prefix_error) {
                    drop(_active_query);
                    self.failed = true;
                    self.session.record_error(context.as_ref());
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    if shutdown
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        || !socket.is_peer_alive()
                    {
                        socket.mark_framing_broken();
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer disconnected during PostgreSQL extended send",
                        ));
                    }
                    write_error(socket, "ERROR", state, &message)?;
                } else {
                    self.collect_retired(context);
                    self.sync_object_accounting();
                    self.result_tracker
                        .record_completion(crate::pg_result::PgQueryCompletionRecord {
                            is_extended: true,
                            row_count,
                            has_binary_column,
                            exec_duration,
                            encode_duration,
                            send_duration,
                            first_data_row_send_offset_nanos: first_data_row_offset,
                            source_rows_bytes,
                            encoded_messages_bytes,
                            copied_slice_bytes: 0,
                            wire_bytes_sent,
                            blocked_send_events,
                            max_frame_write_nanos,
                            peak_pending_send_bytes,
                            pending_send_backpressure_flushes,
                        });
                    drop(_active_query);
                }
                Ok(())
            }
            ExecuteSendPayload::StreamPortal {
                portal_name,
                limit,
                prev_portal_result_bytes,
                base_without_portal_result,
                max_portal_cached_bytes_per_conn,
                was_streaming,
            } => self.send_streaming_portal(
                socket,
                context,
                cancel,
                shutdown,
                _active_query,
                query_started,
                exec_duration,
                portal_name,
                limit,
                prev_portal_result_bytes,
                base_without_portal_result,
                max_portal_cached_bytes_per_conn,
                was_streaming,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_streaming_portal(
        &mut self,
        socket: &mut PgTransport,
        context: &Arc<dyn TiDBContext>,
        cancel: Option<&CancellationToken>,
        shutdown: Option<&std::sync::atomic::AtomicBool>,
        active_query: crate::pg_result::PgActiveQueryGuard,
        query_started: std::time::Instant,
        exec_duration: std::time::Duration,
        portal_name: String,
        limit: u32,
        prev_portal_result_bytes: usize,
        base_without_portal_result: usize,
        max_portal_cached_bytes_per_conn: usize,
        was_streaming: bool,
    ) -> io::Result<()> {
        enum StreamSendErr {
            Protocol(Error),
            Io(io::Error),
        }

        let result_tracker = Arc::clone(&self.result_tracker);
        let object_tracker = Arc::clone(&self.object_tracker);
        let output_budget = result_tracker.output_bounds_budget();
        let cumulative_budget = result_tracker.cumulative_output_budget();
        let pending_budget = result_tracker.pending_send_budget();
        let effective_chunk_limit = pending_budget.effective_chunk_limit();
        let send_deadline = std::time::Instant::now() + result_tracker.total_send_deadline();
        if let Err(error) = socket.begin_response_send(send_deadline) {
            if crate::pg_transport::is_total_send_deadline_error(&error) {
                result_tracker.record_send_deadline_abort();
            } else {
                result_tracker.record_output_write_failure();
            }
            if let Some(portal) = self.portals.get_mut(&portal_name) {
                portal.cumulative_failed = true;
                portal.stream_failed = true;
                portal.messages = None;
                portal.offset = 0;
                portal.close_stream();
            }
            drop(active_query);
            self.collect_retired(context);
            self.sync_object_accounting();
            socket.mark_framing_broken();
            return Err(error);
        }
        let mut send_scope = crate::pg_transport::PgResponseSendScope::new(socket);

        let (result_template, source, formats, command, description, initial_cumulative, initial_returned) = {
            let portal = self
                .portals
                .get(&portal_name)
                .expect("streaming portal must exist");
            let result = portal.stream.as_ref().expect("live result");
            let source = Arc::clone(result.result_set.as_ref().expect("worker result"));
            let mut template = result.clone();
            template.rows.clear();
            template.result_set = None;
            template.response_lifecycle = None;
            (
                template,
                source,
                portal.formats.clone(),
                portal.command.unwrap_or("SELECT"),
                portal.description.clone(),
                portal.cumulative_output_bytes,
                portal.returned,
            )
        };
        let has_binary_column = formats.contains(&1);

        let is_shutdown =
            || shutdown.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        let outcome: std::result::Result<crate::pg_result::PgQueryCompletionRecord, StreamSendErr> =
            (|| {
                if is_shutdown() {
                    result_tracker.record_output_write_failure();
                    return Err(StreamSendErr::Io(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "PostgreSQL service shutting down during streaming portal send",
                    )));
                }
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(StreamSendErr::Protocol(error(
                        "57014",
                        "Query execution was interrupted",
                    )));
                }
                let style = crate::pg_result::interval_style(&result_template, context.as_ref())
                    .map_err(|e| StreamSendErr::Protocol(engine(e)))?;

                let mut encode_duration = std::time::Duration::ZERO;
                let mut send_duration = std::time::Duration::ZERO;
                let mut first_data_row_offset: Option<u64> = None;
                let mut wire_bytes_sent: usize = 0;
                let mut total_encoded_bytes: usize = 0;
                let mut total_source_rows_bytes: usize = 0;
                let mut peak_field_bytes: usize = 0;
                let mut peak_row_bytes: usize = 0;
                let mut peak_frame_bytes: usize = 0;
                let mut page_row_count: usize = 0;
                let mut cumulative_bytes = initial_cumulative;
                let mut any_frame_sent = false;

                let enc_meta_started = std::time::Instant::now();
                let (types, desc_body) = crate::pg_result::encode_row_description_and_types(
                    &result_template,
                    command,
                    &formats,
                    output_budget,
                )
                .map_err(|e| {
                    if let Some(kind) = crate::pg_result::output_bound_error_kind(&e) {
                        result_tracker.record_output_bound_rejection(kind);
                    }
                    StreamSendErr::Protocol(error(
                        crate::pg_result::encoding_sqlstate(&e),
                        &e.to_string(),
                    ))
                })?;
                encode_duration = encode_duration.saturating_add(enc_meta_started.elapsed());
                if !result_template.columns.is_empty() {
                    if description.as_ref() != Some(&desc_body) {
                        return Err(StreamSendErr::Protocol(error(
                            "0A000",
                            "engine prepared and executed result metadata disagree",
                        )));
                    }
                    peak_frame_bytes = peak_frame_bytes.max(desc_body.len());
                }

                let mut chunk: Vec<(u8, Vec<u8>)> = Vec::new();
                let mut chunk_bytes: usize = 0;
                let mut chunk_encoded_guard =
                    crate::pg_result::PgEncodedMessagesGuard::new_empty(&result_tracker);
                let mut chunk_source_guard = result_tracker.track_source_rows(0);
                let mut pending_guard = crate::pg_result::PgPendingSendGuard::new_with_deadline(
                    &result_tracker,
                    send_deadline,
                );

                macro_rules! flush_stream_chunk {
                    ($is_backpressure:expr) => {{
                        if !chunk.is_empty() {
                            if $is_backpressure {
                                pending_guard.record_backpressure_flush();
                            }
                            let batch = std::mem::take(&mut chunk);
                            let batch_guard = std::mem::replace(
                                &mut chunk_encoded_guard,
                                crate::pg_result::PgEncodedMessagesGuard::new_empty(
                                    &result_tracker,
                                ),
                            );
                            debug_assert_eq!(chunk_bytes, batch_guard.bytes());
                            chunk_bytes = 0;
                            if let Err(err) = pending_guard.load_encoded_chunk(
                                batch_guard,
                                pending_budget,
                                cancel,
                                shutdown,
                            ) {
                                if crate::pg_result::is_send_cancelled_error(&err) {
                                    return Err(StreamSendErr::Protocol(error(
                                        "57014",
                                        "Query execution was interrupted",
                                    )));
                                }
                                if err.kind() == io::ErrorKind::InvalidData {
                                    return Err(StreamSendErr::Protocol(error(
                                        crate::pg_result::encoding_sqlstate(&err),
                                        &err.to_string(),
                                    )));
                                }
                                return Err(StreamSendErr::Io(err));
                            }
                            let send_started = std::time::Instant::now();
                            for (tag, body) in batch {
                                let frame_bytes = pending_guard
                                    .write_observed_frame(
                                        send_scope.transport(),
                                        tag,
                                        &body,
                                        output_budget.max_output_frame_bytes,
                                        true,
                                        cancel,
                                        shutdown,
                                    )
                                    .map_err(|err| {
                                        if crate::pg_result::is_send_cancelled_error(&err) {
                                            StreamSendErr::Protocol(error(
                                                "57014",
                                                "Query execution was interrupted",
                                            ))
                                        } else {
                                            StreamSendErr::Io(err)
                                        }
                                    })?;
                                any_frame_sent = true;
                                wire_bytes_sent = wire_bytes_sent.saturating_add(frame_bytes);
                                if tag == b'D' && first_data_row_offset.is_none() {
                                    first_data_row_offset = Some(
                                        query_started
                                            .elapsed()
                                            .as_nanos()
                                            .min(u64::MAX as u128) as u64,
                                    );
                                }
                            }
                            send_duration = send_duration.saturating_add(send_started.elapsed());
                            chunk_source_guard.clear();
                        }
                    }};
                }

                let mut exhausted = false;
                while limit == 0 || page_row_count < limit as usize {
                    if is_shutdown() {
                        result_tracker.record_output_write_failure();
                        return Err(StreamSendErr::Io(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "PostgreSQL service shutting down during streaming portal send",
                        )));
                    }
                    if std::time::Instant::now() >= send_deadline {
                        result_tracker.record_send_deadline_abort();
                        return Err(StreamSendErr::Io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                        )));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(StreamSendErr::Protocol(error(
                            "57014",
                            "Query execution was interrupted",
                        )));
                    }
                    if !send_scope.transport().is_peer_alive() {
                        result_tracker.record_output_write_failure();
                        return Err(StreamSendErr::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer disconnected during PostgreSQL streaming portal send",
                        )));
                    }
                    let row = {
                        let portal = self
                            .portals
                            .get_mut(&portal_name)
                            .expect("streaming portal must exist");
                        if portal.pending.is_empty() {
                            let rows = source
                                .next_chunk()
                                .map_err(|e| StreamSendErr::Protocol(engine(e)))?;
                            if rows.is_empty() {
                                exhausted = true;
                                None
                            } else {
                                portal.pending.extend(rows);
                                portal.pending.pop_front()
                            }
                        } else {
                            portal.pending.pop_front()
                        }
                    };
                    let Some(row) = row else {
                        break;
                    };
                    let row_src_bytes = std::mem::size_of::<Vec<crate::conn::Value>>()
                        .saturating_add(
                            row.iter()
                                .map(crate::pg_result::value_memory_bytes)
                                .fold(0usize, usize::saturating_add),
                        );
                    chunk_source_guard.add_bytes(row_src_bytes);
                    total_source_rows_bytes = total_source_rows_bytes.saturating_add(row_src_bytes);

                    let enc_row_started = std::time::Instant::now();
                    let encoded_row = crate::pg_result::encode_single_data_row(
                        result_template.columns.len(),
                        &result_template.native_types,
                        &row,
                        &types,
                        &formats,
                        style,
                        output_budget,
                        &mut peak_field_bytes,
                    );
                    encode_duration = encode_duration.saturating_add(enc_row_started.elapsed());
                    let body = match encoded_row {
                        Ok(body) => body,
                        Err(err) => {
                            if let Some(kind) = crate::pg_result::output_bound_error_kind(&err) {
                                result_tracker.record_output_bound_rejection(kind);
                            }
                            if any_frame_sent {
                                flush_stream_chunk!(false);
                            } else {
                                chunk.clear();
                                chunk_encoded_guard.clear();
                            }
                            return Err(StreamSendErr::Protocol(error(
                                crate::pg_result::encoding_sqlstate(&err),
                                &err.to_string(),
                            )));
                        }
                    };
                    let frame_wire_bytes = crate::pg_result::encoded_message_wire_bytes(&body);

                    let next_cumulative = match crate::pg_result::checked_cumulative_output_add_frame(
                        cumulative_bytes,
                        frame_wire_bytes,
                        cumulative_budget.max_cumulative_output_bytes,
                    ) {
                        Ok(next) => next,
                        Err(cumulative_err) => {
                            result_tracker.record_output_bounds_sample(
                                peak_field_bytes,
                                peak_row_bytes,
                                peak_frame_bytes,
                            );
                            result_tracker.record_cumulative_output_sample(cumulative_bytes);
                            result_tracker.record_output_bound_rejection(
                                crate::pg_result::PgOutputBoundKind::Cumulative,
                            );
                            if let Some(portal) = self.portals.get_mut(&portal_name) {
                                portal.cumulative_output_bytes = cumulative_bytes;
                                portal.returned = initial_returned + page_row_count;
                                portal.cumulative_failed = true;
                            }
                            if page_row_count > 0 {
                                flush_stream_chunk!(false);
                            } else {
                                chunk.clear();
                                chunk_encoded_guard.clear();
                            }
                            return Err(StreamSendErr::Protocol(error(
                                crate::pg_result::encoding_sqlstate(&cumulative_err),
                                &cumulative_err.to_string(),
                            )));
                        }
                    };

                    if let Err(pending_err) = crate::pg_result::checked_pending_send_single_frame_bytes(
                        frame_wire_bytes,
                        pending_budget,
                    ) {
                        result_tracker.record_output_bounds_sample(
                            peak_field_bytes,
                            peak_row_bytes,
                            peak_frame_bytes,
                        );
                        result_tracker.record_cumulative_output_sample(cumulative_bytes);
                        result_tracker.record_output_bound_rejection(
                            crate::pg_result::PgOutputBoundKind::PendingSend,
                        );
                        if let Some(portal) = self.portals.get_mut(&portal_name) {
                            portal.cumulative_output_bytes = cumulative_bytes;
                            portal.returned = initial_returned + page_row_count;
                            portal.cumulative_failed = true;
                        }
                        if page_row_count > 0 {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            crate::pg_result::encoding_sqlstate(&pending_err),
                            &pending_err.to_string(),
                        )));
                    }

                    if chunk_bytes > 0
                        && chunk_bytes.saturating_add(frame_wire_bytes) > effective_chunk_limit
                    {
                        flush_stream_chunk!(true);
                    }

                    cumulative_bytes = next_cumulative;
                    peak_row_bytes = peak_row_bytes.max(body.len());
                    peak_frame_bytes = peak_frame_bytes.max(body.len());
                    page_row_count += 1;
                    chunk.push((b'D', body));
                    chunk_bytes = chunk_bytes.saturating_add(frame_wire_bytes);
                    chunk_encoded_guard.add_bytes(frame_wire_bytes);
                    total_encoded_bytes = total_encoded_bytes.saturating_add(frame_wire_bytes);
                }

                if is_shutdown() {
                    result_tracker.record_output_write_failure();
                    return Err(StreamSendErr::Io(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "PostgreSQL service shutting down during streaming portal send",
                    )));
                }
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(StreamSendErr::Protocol(error(
                        "57014",
                        "Query execution was interrupted",
                    )));
                }

                result_tracker.record_output_bounds_sample(
                    peak_field_bytes,
                    peak_row_bytes,
                    peak_frame_bytes,
                );
                result_tracker.record_cumulative_output_sample(cumulative_bytes);

                let total_returned = initial_returned + page_row_count;
                if !exhausted {
                    let pending_bytes = {
                        let portal = self
                            .portals
                            .get_mut(&portal_name)
                            .expect("streaming portal must exist");
                        portal.cumulative_output_bytes = cumulative_bytes;
                        portal.returned = total_returned;
                        portal_pending_bytes(&portal.pending)
                    };
                    if base_without_portal_result.saturating_add(pending_bytes)
                        > max_portal_cached_bytes_per_conn
                    {
                        object_tracker.record_portal_cached_bytes_budget_rejection();
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            "54000",
                            "portal cache exceeds maximum byte budget",
                        )));
                    }
                    if !try_commit_portal_result_delta(
                        &object_tracker,
                        &result_tracker,
                        &mut self.accounted_objects,
                        prev_portal_result_bytes,
                        pending_bytes,
                        was_streaming,
                        true,
                    ) {
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            "54000",
                            "global object cache exceeds maximum byte budget",
                        )));
                    }
                    source
                        .on_fetch_returned()
                        .map_err(|e| StreamSendErr::Protocol(engine(e)))?;
                    let suspend_wire_bytes = crate::pg_result::encoded_message_wire_bytes(&[]);
                    if let Err(pending_err) = crate::pg_result::checked_pending_send_single_frame_bytes(
                        suspend_wire_bytes,
                        pending_budget,
                    ) {
                        result_tracker.record_output_bound_rejection(
                            crate::pg_result::PgOutputBoundKind::PendingSend,
                        );
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            crate::pg_result::encoding_sqlstate(&pending_err),
                            &pending_err.to_string(),
                        )));
                    }
                    if chunk_bytes > 0
                        && chunk_bytes.saturating_add(suspend_wire_bytes) > effective_chunk_limit
                    {
                        flush_stream_chunk!(true);
                    }
                    chunk.push((b's', Vec::new()));
                    chunk_bytes = chunk_bytes.saturating_add(suspend_wire_bytes);
                    chunk_encoded_guard.add_bytes(suspend_wire_bytes);
                    total_encoded_bytes = total_encoded_bytes.saturating_add(suspend_wire_bytes);
                } else {
                    source
                        .finish()
                        .map_err(|e| StreamSendErr::Protocol(engine(e)))?;
                    source
                        .close()
                        .map_err(|e| StreamSendErr::Protocol(engine(e)))?;
                    let completion = (
                        b'C',
                        if command == "SELECT" {
                            format!("SELECT {total_returned}\0").into_bytes()
                        } else {
                            format!("{command}\0").into_bytes()
                        },
                    );
                    if let Err(e) = crate::pg_result::checked_output_frame_wire_length(
                        completion.1.len(),
                        output_budget.max_output_frame_bytes,
                    ) {
                        if let Some(kind) = crate::pg_result::output_bound_error_kind(&e) {
                            result_tracker.record_output_bound_rejection(kind);
                        }
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            crate::pg_result::encoding_sqlstate(&e),
                            &e.to_string(),
                        )));
                    }
                    let completion_wire_bytes =
                        crate::pg_result::encoded_message_wire_bytes(&completion.1);
                    if let Err(pending_err) = crate::pg_result::checked_pending_send_single_frame_bytes(
                        completion_wire_bytes,
                        pending_budget,
                    ) {
                        result_tracker.record_output_bound_rejection(
                            crate::pg_result::PgOutputBoundKind::PendingSend,
                        );
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            crate::pg_result::encoding_sqlstate(&pending_err),
                            &pending_err.to_string(),
                        )));
                    }
                    let completion_bytes = portal_messages_bytes(std::slice::from_ref(&completion));
                    if base_without_portal_result.saturating_add(completion_bytes)
                        > max_portal_cached_bytes_per_conn
                    {
                        object_tracker.record_portal_cached_bytes_budget_rejection();
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            "54000",
                            "portal cache exceeds maximum byte budget",
                        )));
                    }
                    if !try_commit_portal_result_delta(
                        &object_tracker,
                        &result_tracker,
                        &mut self.accounted_objects,
                        prev_portal_result_bytes,
                        completion_bytes,
                        was_streaming,
                        false,
                    ) {
                        if any_frame_sent {
                            flush_stream_chunk!(false);
                        } else {
                            chunk.clear();
                            chunk_encoded_guard.clear();
                        }
                        return Err(StreamSendErr::Protocol(error(
                            "54000",
                            "global object cache exceeds maximum byte budget",
                        )));
                    }
                    if let Some(portal) = self.portals.get_mut(&portal_name) {
                        portal.cumulative_output_bytes = cumulative_bytes;
                        portal.returned = total_returned;
                        portal.close_stream();
                        portal.messages = Some(vec![completion.clone()]);
                        portal.offset = 1;
                    }
                    if chunk_bytes > 0
                        && chunk_bytes.saturating_add(completion_wire_bytes) > effective_chunk_limit
                    {
                        flush_stream_chunk!(true);
                    }
                    chunk.push(completion);
                    chunk_bytes = chunk_bytes.saturating_add(completion_wire_bytes);
                    chunk_encoded_guard.add_bytes(completion_wire_bytes);
                    total_encoded_bytes = total_encoded_bytes.saturating_add(completion_wire_bytes);
                }

                flush_stream_chunk!(false);
                debug_assert_eq!(chunk_bytes, 0);
                debug_assert!(any_frame_sent);
                let blocked_send_events = pending_guard.blocked_send_events();
                let max_frame_write_nanos = pending_guard.max_frame_write_nanos();
                let peak_pending_send_bytes = pending_guard.peak_pending_send_bytes();
                let pending_send_backpressure_flushes = pending_guard.backpressure_flushes();
                drop(pending_guard);
                drop(chunk_encoded_guard);
                drop(chunk_source_guard);

                Ok(crate::pg_result::PgQueryCompletionRecord {
                    is_extended: true,
                    row_count: page_row_count,
                    has_binary_column,
                    exec_duration,
                    encode_duration,
                    send_duration,
                    first_data_row_send_offset_nanos: first_data_row_offset,
                    source_rows_bytes: total_source_rows_bytes,
                    encoded_messages_bytes: total_encoded_bytes,
                    copied_slice_bytes: 0,
                    wire_bytes_sent,
                    blocked_send_events,
                    max_frame_write_nanos,
                    peak_pending_send_bytes,
                    pending_send_backpressure_flushes,
                })
            })();
        drop(send_scope);

        match outcome {
            Ok(record) => {
                self.collect_retired(context);
                self.sync_object_accounting();
                result_tracker.record_completion(record);
                drop(active_query);
                Ok(())
            }
            Err(StreamSendErr::Protocol((state, message))) => {
                if let Some(portal) = self.portals.get_mut(&portal_name) {
                    portal.cumulative_failed = true;
                    portal.stream_failed = true;
                    portal.messages = None;
                    portal.offset = 0;
                    portal.close_stream();
                }
                drop(active_query);
                self.failed = true;
                self.session.record_error(context.as_ref());
                self.collect_retired(context);
                self.sync_object_accounting();
                if is_shutdown() || !socket.is_peer_alive() {
                    socket.mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "peer disconnected during PostgreSQL streaming portal send",
                    ));
                }
                write_error(socket, "ERROR", state, &message)
            }
            Err(StreamSendErr::Io(error)) => {
                if let Some(portal) = self.portals.get_mut(&portal_name) {
                    portal.cumulative_failed = true;
                    portal.stream_failed = true;
                    portal.messages = None;
                    portal.offset = 0;
                    portal.close_stream();
                }
                drop(active_query);
                self.collect_retired(context);
                self.sync_object_accounting();
                socket.mark_framing_broken();
                Err(error)
            }
        }
    }

    fn process(
        &mut self,
        tag: u8,
        body: &[u8],
        context: &Arc<dyn TiDBContext>,
        cancel: Option<&CancellationToken>,
        execute_telemetry: &mut Option<ExecuteSendTelemetry>,
        execute: impl FnOnce(
            u32,
            &[BinaryParam],
            Option<crate::pg_catalog::CatalogQuery>,
        ) -> io::Result<crate::conn::ConnResult<QueryResult>>,
    ) -> Result<Vec<(u8, Vec<u8>)>> {
        let mut reader = Reader { bytes: body };
        match tag {
            b'P' => {
                let name = reader.string_slice()?;
                let sql_slice = reader.string_slice()?;
                let count = reader.count()?;
                let oids_bytes = reader.take(
                    count
                        .checked_mul(4)
                        .ok_or_else(|| error("08P01", "truncated extended message"))?,
                )?;
                reader.end()?;
                let input_budget = self.admission_tracker.input_budget();
                if sql_slice.len() > input_budget.max_sql_text_bytes {
                    self.admission_tracker.record_sql_text_budget_rejection();
                    return Err(error("54000", "SQL text exceeds maximum byte budget"));
                }
                if count > input_budget.max_bind_param_count {
                    self.admission_tracker
                        .record_bind_param_count_budget_rejection();
                    return Err(error(
                        "54000",
                        "parameter count exceeds maximum parameter budget",
                    ));
                }
                self.admission_tracker.record_sql_text_bytes(sql_slice.len());
                if !name.is_empty() && self.statements.contains_key(name) {
                    return Err(error("42P05", "prepared statement already exists"));
                }
                let statement_budget = self.object_tracker.statement_budget();
                let replacing_unnamed = name.is_empty() && self.statements.contains_key("");
                let next_count = if replacing_unnamed {
                    self.statements.len()
                } else {
                    self.statements.len().saturating_add(1)
                };
                if next_count > statement_budget.max_statements_per_conn {
                    self.object_tracker
                        .record_statement_count_budget_rejection();
                    return Err(error(
                        "54000",
                        "prepared statement count exceeds maximum budget",
                    ));
                }
                let existing_unnamed_bytes = if replacing_unnamed {
                    self.statements
                        .get("")
                        .map_or(0, |prev| statement_cache_bytes("", prev))
                } else {
                    0
                };
                let base_statement_bytes = self
                    .current_statement_cache_bytes()
                    .saturating_sub(existing_unnamed_bytes);
                let min_new_statement_bytes = name.len().saturating_add(sql_slice.len());
                if base_statement_bytes.saturating_add(min_new_statement_bytes)
                    > statement_budget.max_statement_cache_bytes_per_conn
                {
                    self.object_tracker
                        .record_statement_cache_bytes_budget_rejection();
                    return Err(error(
                        "54000",
                        "prepared statement cache exceeds maximum byte budget",
                    ));
                }
                let freed_portal_bytes_on_replace = if replacing_unnamed || name.is_empty() {
                    self.portals
                        .iter()
                        .filter(|(portal_name, portal)| {
                            portal.statement_name == name
                                || (name.is_empty() && portal_name.is_empty())
                        })
                        .map(|(portal_name, portal)| portal_cache_bytes(portal_name, portal))
                        .fold(0usize, usize::saturating_add)
                } else {
                    0
                };
                let min_global_net_growth = min_new_statement_bytes.saturating_sub(
                    existing_unnamed_bytes.saturating_add(freed_portal_bytes_on_replace),
                );
                if min_global_net_growth > 0
                    && !self
                        .object_tracker
                        .precheck_global_object_cache_bytes(min_global_net_growth)
                {
                    return Err(error(
                        "54000",
                        "global object cache exceeds maximum byte budget",
                    ));
                }
                let name = name.to_owned();
                let sql = sql_slice.to_owned();
                let mut oids = Vec::with_capacity(count);
                for chunk in oids_bytes.chunks_exact(4) {
                    oids.push(u32::from_be_bytes(chunk.try_into().unwrap()));
                }
                let mut diagnostics = crate::pg_result::time_precision_diagnostics(&sql)?;
                let statement = self.prepare(sql, oids, context)?;
                let exact_new_statement_bytes = statement_cache_bytes(&name, &statement);
                if base_statement_bytes.saturating_add(exact_new_statement_bytes)
                    > statement_budget.max_statement_cache_bytes_per_conn
                {
                    if statement.has_engine_handle() {
                        let _ = context.close_prepared_statement(statement.metadata.statement_id);
                    }
                    self.object_tracker
                        .record_statement_cache_bytes_budget_rejection();
                    return Err(error(
                        "54000",
                        "prepared statement cache exceeds maximum byte budget",
                    ));
                }
                let mut next_usage = self.current_object_usage();
                if let Some(previous) = self.statements.get(&name) {
                    next_usage.statements = next_usage.statements.saturating_sub(1);
                    next_usage.statement_bytes = next_usage
                        .statement_bytes
                        .saturating_sub(statement_cache_bytes(&name, previous));
                }
                if replacing_unnamed || name.is_empty() {
                    for (portal_name, portal) in &self.portals {
                        if portal.statement_name == name
                            || (name.is_empty() && portal_name.is_empty())
                        {
                            next_usage.portals = next_usage.portals.saturating_sub(1);
                            if portal.stream.is_some() {
                                next_usage.streaming_portals =
                                    next_usage.streaming_portals.saturating_sub(1);
                            }
                            next_usage.portal_cached_bytes = next_usage
                                .portal_cached_bytes
                                .saturating_sub(portal_cache_bytes(portal_name, portal));
                            next_usage.portal_arg_bytes = next_usage
                                .portal_arg_bytes
                                .saturating_sub(portal_arg_bytes(portal));
                            next_usage.portal_result_bytes = next_usage
                                .portal_result_bytes
                                .saturating_sub(portal_result_bytes(portal));
                        }
                    }
                }
                next_usage.statements = next_usage.statements.saturating_add(1);
                next_usage.statement_bytes = next_usage
                    .statement_bytes
                    .saturating_add(exact_new_statement_bytes);
                if !self.try_commit_object_usage(next_usage) {
                    if statement.has_engine_handle() {
                        let _ = context.close_prepared_statement(statement.metadata.statement_id);
                    }
                    return Err(error(
                        "54000",
                        "global object cache exceeds maximum byte budget",
                    ));
                }
                if let Some(previous) = self.statements.remove(&name) {
                    self.portals.retain(|_, p| p.statement_name != name);
                    if previous.has_engine_handle()
                        && let Err(e) =
                            context.close_prepared_statement(previous.metadata.statement_id)
                    {
                        if statement.has_engine_handle() {
                            let _ =
                                context.close_prepared_statement(statement.metadata.statement_id);
                        }
                        return Err(engine(e));
                    }
                }
                if name.is_empty() {
                    self.portals.remove("");
                }
                self.statements.insert(name, statement);
                diagnostics.push((b'1', vec![]));
                Ok(diagnostics)
            }
            b'B' => {
                let name = reader.string_slice()?;
                let statement_name = reader.string_slice()?;
                if self.session.transaction_status(context.as_ref()) == b'E' {
                    let command = self
                        .statements
                        .get(statement_name)
                        .ok_or_else(|| error("26000", "unknown prepared statement"))?
                        .command;
                    if !matches!(command, Some("ROLLBACK" | "COMMIT")) {
                        return Err(error(
                            "25P02",
                            "current transaction is aborted, commands ignored until end of transaction block",
                        ));
                    }
                }
                if !name.is_empty() && self.portals.contains_key(name) {
                    return Err(error("42P03", "portal already exists"));
                }
                self.reanalyze(statement_name, context)?;
                let statement = self
                    .statements
                    .get(statement_name)
                    .ok_or_else(|| error("26000", "unknown prepared statement"))?;
                let formats = reader.count()?;
                let param_format_bytes = reader.take(
                    formats
                        .checked_mul(2)
                        .ok_or_else(|| error("08P01", "truncated extended message"))?,
                )?;
                for chunk in param_format_bytes.chunks_exact(2) {
                    let format = i16::from_be_bytes(chunk.try_into().unwrap());
                    let format =
                        usize::try_from(format).map_err(|_| error("08P01", "negative count"))?;
                    if format > 1 {
                        return Err(error("08P01", "invalid parameter format code"));
                    }
                }
                let count = reader.count()?;
                if count != statement.oids.len()
                    || !(formats == 0 || formats == 1 || formats == count)
                {
                    return Err(error("08P01", "parameter count mismatch"));
                }
                let input_budget = self.admission_tracker.input_budget();
                let mut raw_parameters = Vec::with_capacity(
                    count
                        .min(reader.bytes.len() / 4)
                        .min(input_budget.max_bind_param_count),
                );
                let mut max_single_param_bytes = 0usize;
                let mut total_param_bytes = 0usize;
                for index in 0..count {
                    let format = if formats == 0 {
                        0
                    } else if formats == 1 {
                        usize::from(u16::from_be_bytes(
                            param_format_bytes[0..2].try_into().unwrap(),
                        ))
                    } else {
                        let offset = index * 2;
                        usize::from(u16::from_be_bytes(
                            param_format_bytes[offset..offset + 2].try_into().unwrap(),
                        ))
                    };
                    let length = i32::from_be_bytes(reader.take(4)?.try_into().unwrap());
                    let value = if length == -1 {
                        None
                    } else {
                        let raw = reader.take(
                            usize::try_from(length)
                                .map_err(|_| error("08P01", "invalid parameter length"))?,
                        )?;
                        max_single_param_bytes = max_single_param_bytes.max(raw.len());
                        total_param_bytes = total_param_bytes.saturating_add(raw.len());
                        Some(raw)
                    };
                    raw_parameters.push((format, value));
                }
                let result_format_count = reader.count()?;
                if statement.copy_statement.is_none()
                    && !(result_format_count == 0
                        || result_format_count == 1
                        || result_format_count == statement.metadata.columns.len())
                {
                    return Err(error("08P01", "result format count mismatch"));
                }
                let result_format_bytes = reader.take(
                    result_format_count
                        .checked_mul(2)
                        .ok_or_else(|| error("08P01", "truncated extended message"))?,
                )?;
                for chunk in result_format_bytes.chunks_exact(2) {
                    let format = i16::from_be_bytes(chunk.try_into().unwrap());
                    let format =
                        usize::try_from(format).map_err(|_| error("08P01", "negative count"))?;
                    if format > 1 {
                        return Err(error("08P01", "invalid result format code"));
                    }
                }
                reader.end()?;
                // Frame errors take precedence over budget and type-specific payload errors.
                if count > input_budget.max_bind_param_count {
                    self.admission_tracker
                        .record_bind_param_count_budget_rejection();
                    return Err(error(
                        "54000",
                        "parameter count exceeds maximum parameter budget",
                    ));
                }
                if max_single_param_bytes > input_budget.max_single_param_bytes {
                    self.admission_tracker
                        .record_single_param_budget_rejection();
                    return Err(error(
                        "54000",
                        "single bind parameter exceeds maximum byte budget",
                    ));
                }
                if total_param_bytes > input_budget.max_bind_total_param_bytes {
                    self.admission_tracker
                        .record_bind_total_param_budget_rejection();
                    return Err(error(
                        "54000",
                        "total bind parameters exceed maximum byte budget",
                    ));
                }
                self.admission_tracker.record_bind_params(
                    count,
                    max_single_param_bytes,
                    total_param_bytes,
                );
                let portal_budget = self.object_tracker.portal_budget();
                let replacing_unnamed = name.is_empty() && self.portals.contains_key("");
                let next_portal_count = if replacing_unnamed {
                    self.portals.len()
                } else {
                    self.portals.len().saturating_add(1)
                };
                if next_portal_count > portal_budget.max_portals_per_conn {
                    self.object_tracker.record_portal_count_budget_rejection();
                    return Err(error("54000", "portal count exceeds maximum budget"));
                }
                let existing_unnamed_portal_bytes = if replacing_unnamed {
                    self.portals
                        .get("")
                        .map_or(0, |prev| portal_cache_bytes("", prev))
                } else {
                    0
                };
                let base_portal_bytes = self
                    .current_portal_cached_bytes()
                    .saturating_sub(existing_unnamed_portal_bytes);
                let min_new_portal_bytes = name.len().saturating_add(statement_name.len());
                if base_portal_bytes.saturating_add(min_new_portal_bytes)
                    > portal_budget.max_portal_cached_bytes_per_conn
                {
                    self.object_tracker
                        .record_portal_cached_bytes_budget_rejection();
                    return Err(error("54000", "portal cache exceeds maximum byte budget"));
                }
                let min_global_portal_growth =
                    min_new_portal_bytes.saturating_sub(existing_unnamed_portal_bytes);
                if min_global_portal_growth > 0
                    && !self
                        .object_tracker
                        .precheck_global_object_cache_bytes(min_global_portal_growth)
                {
                    return Err(error(
                        "54000",
                        "global object cache exceeds maximum byte budget",
                    ));
                }
                let result_formats = if statement.copy_statement.is_some() {
                    Vec::new()
                } else if result_format_count == 0 {
                    vec![0; statement.metadata.columns.len()]
                } else if result_format_count == 1 {
                    let format = usize::from(u16::from_be_bytes(
                        result_format_bytes[0..2].try_into().unwrap(),
                    ));
                    vec![format; statement.metadata.columns.len()]
                } else {
                    let mut parsed = Vec::with_capacity(result_format_count);
                    for chunk in result_format_bytes.chunks_exact(2) {
                        parsed.push(usize::from(u16::from_be_bytes(chunk.try_into().unwrap())));
                    }
                    parsed
                };
                let mut args = Vec::new();
                let mut catalog_values = Vec::new();
                let date_context = if statement.catalog.is_none()
                    && statement
                        .oids
                        .iter()
                        .any(|oid| matches!(oid, 1082 | 1182 | 1114 | 1115 | 1185 | 1184))
                {
                    Some(context.pg_date_context(None).map_err(engine)?)
                } else {
                    None
                };
                for (oid, (format, value)) in statement.oids.iter().zip(raw_parameters) {
                    if statement.catalog.is_some() {
                        catalog_values.push(if format == 1 {
                            catalog_binary_parameter(*oid, value)?
                        } else {
                            catalog_parameter(*oid, value)?
                        });
                    } else {
                        args.push(if format == 1 {
                            binary_parameter(*oid, value)?
                        } else {
                            if *oid == 1186 && value.is_some() {
                                let text = std::str::from_utf8(value.unwrap()).map_err(|_| {
                                    error("22021", "invalid UTF-8 interval parameter")
                                })?;
                                if text.contains('\0') {
                                    return Err(error("22021", "NUL in interval parameter"));
                                }
                                let v = astersql_types::pg_temporal::PgInterval::parse_with_style(
                                    text,
                                    context.pg_interval_style(None).map_err(engine)?,
                                )
                                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
                                parameter(*oid, Some(v.to_string().as_bytes()))?
                            } else if *oid == 1184 && value.is_some() {
                                let text = std::str::from_utf8(value.unwrap()).map_err(|_| {
                                    error("22021", "invalid UTF-8 temporal parameter")
                                })?;
                                if text.contains('\0') {
                                    return Err(error("22021", "NUL in temporal parameter"));
                                }
                                let canonical =
                                    context.pg_timestamptz_input(text).map_err(engine)?;
                                parameter(*oid, Some(canonical.as_bytes()))?
                            } else if *oid == 1187 && value.is_some() {
                                use astersql_types::pg_array::{
                                    PgArray, PgArrayElement, PgArrayTextError,
                                };
                                let style = context.pg_interval_style(None).map_err(engine)?;
                                let array = PgArray::from_text_with(
                                    value.unwrap(),
                                    1186,
                                    -1,
                                    b',',
                                    |text, _| {
                                        astersql_types::pg_temporal::PgInterval::parse_with_style(
                                            text, style,
                                        )
                                        .map(PgArrayElement::Interval)
                                        .map_err(|e| error(e.sqlstate(), &e.to_string()))
                                    },
                                )
                                .map_err(|e| match e {
                                    PgArrayTextError::Element(e) => e,
                                    e => error(e.sqlstate().unwrap_or("XX000"), &e.to_string()),
                                })?;
                                let canonical = array.to_text(b',').map_err(|e| {
                                    error(e.sqlstate().unwrap_or("XX000"), &e.to_string())
                                })?;
                                parameter(*oid, Some(canonical.as_bytes()))?
                            } else if *oid == 1185 && value.is_some() {
                                use astersql_types::pg_array::{
                                    PgArray, PgArrayElement, PgArrayTextError,
                                };
                                let array = PgArray::from_text_with(
                                    value.unwrap(),
                                    1184,
                                    -1,
                                    b',',
                                    |text, _| {
                                        let canonical =
                                            context.pg_timestamptz_input(text).map_err(engine)?;
                                        canonical
                                            .parse::<astersql_types::pg_temporal::PgTimestampTz>()
                                            .map(PgArrayElement::Timestamptz)
                                            .map_err(|e| error(e.sqlstate(), &e.to_string()))
                                    },
                                )
                                .map_err(|e| match e {
                                    PgArrayTextError::Element(e) => e,
                                    e => error(e.sqlstate().unwrap_or("XX000"), &e.to_string()),
                                })?;
                                let canonical = array.to_text(b',').map_err(|e| {
                                    error(e.sqlstate().unwrap_or("XX000"), &e.to_string())
                                })?;
                                parameter(*oid, Some(canonical.as_bytes()))?
                            } else if matches!(*oid, 1182 | 1115 | 1185) && value.is_some() {
                                let canonical =
                                    array_text_with_context(value.unwrap(), *oid, date_context)?
                                        .to_text(b',')
                                        .map_err(|e| {
                                            error(e.sqlstate().unwrap_or("XX000"), &e.to_string())
                                        })?;
                                parameter(*oid, Some(canonical.as_bytes()))?
                            } else if matches!(*oid, 1082 | 1114) && value.is_some() {
                                let text = std::str::from_utf8(value.unwrap()).map_err(|_| {
                                    error("22021", "invalid UTF-8 temporal parameter")
                                })?;
                                if text.contains('\0') {
                                    return Err(error("22021", "NUL in temporal parameter"));
                                }
                                let date = if *oid == 1082 {
                                    astersql_types::pg_temporal::PgDate::parse_with_context(
                                        text,
                                        date_context.unwrap(),
                                    )
                                    .map(|v| v.to_string())
                                } else {
                                    astersql_types::pg_temporal::PgTimestamp::parse_with_context(
                                        text,
                                        date_context.unwrap(),
                                    )
                                    .map(|v| v.to_string())
                                }
                                .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
                                parameter(*oid, Some(date.as_bytes()))?
                            } else {
                                parameter(*oid, value)?
                            }
                        });
                    }
                }
                for &(index, fields, precision) in &statement.interval_modifiers {
                    if statement.oids.get(index) == Some(&1187)
                        && let Some(argument) = args.get(index).filter(|arg| !arg.is_null)
                    {
                        array_text(&argument.value, 1187)?
                            .elements()
                            .iter()
                            .flatten()
                            .try_for_each(|v| {
                                let astersql_types::pg_array::PgArrayElement::Interval(v) = v
                                else {
                                    unreachable!()
                                };
                                v.apply_typmod(fields, precision)
                                    .map(|_| ())
                                    .map_err(|e| error(e.sqlstate(), &e.to_string()))
                            })?;
                    }
                    if statement.oids.get(index) == Some(&1186)
                        && let Some(argument) = args.get(index).filter(|arg| !arg.is_null)
                    {
                        // The parameter codec already validated text/binary and
                        // froze IntervalStyle. Validate its cast before BindComplete;
                        // Execute still consumes the original value and the same cast.
                        std::str::from_utf8(&argument.value)
                            .map_err(|_| error("22021", "invalid interval parameter"))?
                            .parse::<astersql_types::pg_temporal::PgInterval>()
                            .and_then(|value| value.apply_typmod(fields, precision))
                            .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
                    }
                }
                for &(index, _, _) in &statement.interval_time_parameters {
                    if statement.oids.get(index) == Some(&1186)
                        && let Some(argument) = args.get(index).filter(|arg| !arg.is_null)
                    {
                        // Only direct interval parameters cast to time are inspected.
                        // Keep the original parameter for Execute and skip lazy branches.
                        let interval = std::str::from_utf8(&argument.value)
                            .map_err(|_| error("22021", "invalid interval parameter"))?
                            .parse::<astersql_types::pg_temporal::PgInterval>()
                            .map_err(|e| error(e.sqlstate(), &e.to_string()))?;
                        if matches!(
                            interval.components(),
                            (i32::MAX, i32::MAX, i64::MAX) | (i32::MIN, i32::MIN, i64::MIN)
                        ) {
                            return Err(error("22008", "cannot convert infinite interval to time"));
                        }
                    }
                }
                if statement.postgresql_conflict.is_some() {
                    conflict_plan(&statement.original_sql, context.as_ref(), true)?;
                }
                let mut execution_metadata = statement.metadata.clone();
                if !execution_metadata.execution_native_types.is_empty() {
                    execution_metadata.native_types =
                        execution_metadata.execution_native_types.clone();
                }
                let description = description_formats_with_budget(
                    &execution_metadata,
                    &result_formats,
                    statement.command.unwrap_or("SELECT"),
                    self.result_tracker.output_bounds_budget(),
                    Some(self.result_tracker.as_ref()),
                )?;
                let mut catalog = statement.catalog.clone();
                if let Some(query) = &mut catalog {
                    query.bind_values(catalog_values)?;
                }
                let exact_arg_bytes = statement
                    .mapping
                    .iter()
                    .map(|i| args[*i].value.len())
                    .fold(0usize, usize::saturating_add);
                let exact_desc_bytes = description.as_ref().map_or(0, Vec::len);
                let exact_new_portal_bytes = name
                    .len()
                    .saturating_add(statement_name.len())
                    .saturating_add(exact_desc_bytes)
                    .saturating_add(exact_arg_bytes);
                if base_portal_bytes.saturating_add(exact_new_portal_bytes)
                    > portal_budget.max_portal_cached_bytes_per_conn
                {
                    self.object_tracker
                        .record_portal_cached_bytes_budget_rejection();
                    return Err(error("54000", "portal cache exceeds maximum byte budget"));
                }
                let new_portal = Portal {
                    integer_parameters: !statement.mapping.is_empty()
                        && statement
                            .metadata
                            .parameter_cast_oids
                            .iter()
                            .all(|oid| *oid != 0),
                    catalog,
                    session_query: statement.session_query.clone(),
                    copy_statement: statement.copy_statement.clone(),
                    copy_sql: statement
                        .copy_statement
                        .as_ref()
                        .map(|_| statement.original_sql.clone()),
                    statement_name: statement_name.to_owned(),
                    columns: statement.metadata.columns.clone(),
                    native_types: execution_metadata.native_types.clone(),
                    column_origins: statement.metadata.column_origins.clone(),
                    statement: statement.metadata.statement_id,
                    args: statement.mapping.iter().map(|i| args[*i].clone()).collect(),
                    description,
                    formats: result_formats,
                    command: statement.command,
                    returning: statement.returning,
                    postgresql_conflict: statement.postgresql_conflict.clone(),
                    stream: None,
                    pending: VecDeque::new(),
                    returned: 0,
                    stream_failed: false,
                    messages: None,
                    offset: 0,
                    cumulative_output_bytes: 0,
                    cumulative_truncated: false,
                    cumulative_failed: false,
                };
                let mut next_usage = self.current_object_usage();
                if let Some(previous) = self.portals.get(name) {
                    next_usage.portals = next_usage.portals.saturating_sub(1);
                    if previous.stream.is_some() {
                        next_usage.streaming_portals =
                            next_usage.streaming_portals.saturating_sub(1);
                    }
                    next_usage.portal_cached_bytes = next_usage
                        .portal_cached_bytes
                        .saturating_sub(portal_cache_bytes(name, previous));
                    next_usage.portal_arg_bytes = next_usage
                        .portal_arg_bytes
                        .saturating_sub(portal_arg_bytes(previous));
                    next_usage.portal_result_bytes = next_usage
                        .portal_result_bytes
                        .saturating_sub(portal_result_bytes(previous));
                }
                next_usage.portals = next_usage.portals.saturating_add(1);
                next_usage.portal_cached_bytes = next_usage
                    .portal_cached_bytes
                    .saturating_add(exact_new_portal_bytes);
                next_usage.portal_arg_bytes = next_usage
                    .portal_arg_bytes
                    .saturating_add(exact_arg_bytes);
                if !self.try_commit_object_usage(next_usage) {
                    return Err(error(
                        "54000",
                        "global object cache exceeds maximum byte budget",
                    ));
                }
                self.portals.insert(name.to_owned(), new_portal);
                Ok(vec![(b'2', vec![])])
            }
            b'D' => {
                let kind = reader.take(1)?[0];
                let name = reader.string()?;
                reader.end()?;
                match kind {
                    b'S' => {
                        self.reanalyze(&name, context)?;
                        let statement = self
                            .statements
                            .get(&name)
                            .ok_or_else(|| error("26000", "unknown prepared statement"))?;
                        let mut messages = Vec::new();
                        messages.push(
                            description_formats_with_budget(
                                &statement.metadata,
                                &[],
                                statement.command.unwrap_or("SELECT"),
                                self.result_tracker.output_bounds_budget(),
                                Some(self.result_tracker.as_ref()),
                            )?
                            .map_or((b'n', vec![]), |body| (b'T', body)),
                        );
                        Ok(messages)
                    }
                    b'P' => {
                        let portal = self
                            .portals
                            .get(&name)
                            .ok_or_else(|| error("34000", "unknown portal"))?;
                        if let Some(body) = &portal.description {
                            let max_frame_bytes = self
                                .result_tracker
                                .output_bounds_budget()
                                .max_output_frame_bytes;
                            if let Err(e) = crate::pg_result::checked_output_frame_wire_length(
                                body.len(),
                                max_frame_bytes,
                            ) {
                                if let Some(kind) = crate::pg_result::output_bound_error_kind(&e) {
                                    self.result_tracker.record_output_bound_rejection(kind);
                                }
                                return Err(error(
                                    crate::pg_result::encoding_sqlstate(&e),
                                    &e.to_string(),
                                ));
                            }
                        }
                        Ok(vec![
                            portal
                                .description
                                .clone()
                                .map_or((b'n', vec![]), |body| (b'T', body)),
                        ])
                    }
                    _ => Err(error("08P01", "invalid Describe target")),
                }
            }
            b'E' => {
                let name = reader.string()?;
                let limit = reader.u32()?;
                reader.end()?;
                if limit > i32::MAX as u32 {
                    return Err(error("08P01", "negative row limit"));
                }
                let result_tracker = self.result_tracker.clone();
                let object_tracker = self.object_tracker.clone();
                let portal_budget = object_tracker.portal_budget();
                let current_portal_result_bytes =
                    self.portals.get(&name).map_or(0, portal_result_bytes);
                let base_without_portal_result = self
                    .current_portal_cached_bytes()
                    .saturating_sub(current_portal_result_bytes);
                let query_started = std::time::Instant::now();
                let active_query = result_tracker.begin_query();
                let portal = self
                    .portals
                    .get_mut(&name)
                    .ok_or_else(|| error("34000", "unknown portal"))?;
                if portal.command.is_none() {
                    return Ok(vec![(b'I', vec![])]);
                }
                self.session.check_session_transaction_command(
                    portal.command,
                    portal.session_query.as_ref(),
                    context.as_ref(),
                )?;
                if portal.stream.is_some() || portal.stream_failed {
                    if portal.stream_failed || portal.cumulative_failed {
                        return Err(error("34000", "portal execution has failed"));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        portal.stream_failed = true;
                        portal.close_stream();
                        return Err(error("57014", "Query execution was interrupted"));
                    }
                    *execute_telemetry = Some(ExecuteSendTelemetry {
                        _active_query: active_query,
                        query_started,
                        exec_duration: std::time::Duration::ZERO,
                        encode_duration: std::time::Duration::ZERO,
                        payload: ExecuteSendPayload::StreamPortal {
                            portal_name: name,
                            limit,
                            prev_portal_result_bytes: current_portal_result_bytes,
                            base_without_portal_result,
                            max_portal_cached_bytes_per_conn: portal_budget
                                .max_portal_cached_bytes_per_conn,
                            was_streaming: true,
                        },
                    });
                    return Ok(Vec::new());
                }
                if portal.cumulative_failed {
                    return Err(error("34000", "portal execution has failed"));
                }
                if portal
                    .postgresql_conflict
                    .as_ref()
                    .is_some_and(|clause| !crate::pg_result::supported_conflict_action(clause))
                {
                    return Err(error(
                        "0A000",
                        "PostgreSQL ON CONFLICT DO NOTHING is unsupported by the shared executor",
                    ));
                }
                if portal.returning
                    && !matches!(portal.command, Some("INSERT" | "UPDATE" | "DELETE"))
                {
                    return Err(error(
                        "0A000",
                        "DML RETURNING is unsupported by the PostgreSQL listener",
                    ));
                }
                let mut exec_duration = std::time::Duration::ZERO;
                let mut encode_duration = std::time::Duration::ZERO;
                let mut source_rows_bytes = 0usize;
                let mut encoded_messages_bytes = 0usize;
                if portal.messages.is_none() {
                    let Some(command) = portal.command else {
                        return Ok(vec![(b'I', vec![])]);
                    };
                    if self.session.failed_commit(command, context.as_ref()) {
                        transaction_control(context, "ROLLBACK")?;
                        self.session
                            .record_success(Some("ROLLBACK"), context.as_ref());
                        let mut messages = self.session.take_parameter_statuses();
                        messages.push((b'C', b"ROLLBACK\0".to_vec()));
                        portal.offset = 1;
                        portal.messages = Some(vec![(b'C', b"ROLLBACK\0".to_vec())]);
                        self.clear_portals_if_idle(context);
                        return Ok(messages);
                    }
                    let repeated_begin = if self.implicit_transaction {
                        None
                    } else {
                        self.session.repeated_begin(command, context.as_ref())
                    };
                    let control_noop = repeated_begin
                        .or_else(|| self.session.outside_end(command, context.as_ref()));
                    if let Some(messages) = control_noop {
                        if context.in_transaction() {
                            let noop_bytes = portal_messages_bytes(&messages);
                            if base_without_portal_result.saturating_add(noop_bytes)
                                > portal_budget.max_portal_cached_bytes_per_conn
                            {
                                object_tracker.record_portal_cached_bytes_budget_rejection();
                                return Err(error(
                                    "54000",
                                    "portal cache exceeds maximum byte budget",
                                ));
                            }
                            if !try_commit_portal_result_delta(
                                &object_tracker,
                                &result_tracker,
                                &mut self.accounted_objects,
                                current_portal_result_bytes,
                                noop_bytes,
                                false,
                                false,
                            ) {
                                return Err(error(
                                    "54000",
                                    "global object cache exceeds maximum byte budget",
                                ));
                            }
                        }
                        // Complete this portal without starting a native command.
                        // A later Execute replays only CommandComplete.
                        portal.offset = messages.len();
                        portal.messages = Some(messages.clone());
                        return Ok(messages);
                    }
                    if command == "BEGIN" {
                        // BEGIN in a pending implicit segment promotes the same
                        // shared transaction to explicit client ownership.
                        self.implicit_transaction = false;
                    } else if matches!(command, "INSERT" | "UPDATE" | "DELETE")
                        && !context.in_transaction()
                    {
                        transaction_control(context, "BEGIN")?;
                        self.implicit_transaction = true;
                        self.session.record_success(Some("BEGIN"), context.as_ref());
                    }
                    let mut utility_notices = if command == "DROP TABLE" {
                        self.statements
                            .get(&portal.statement_name)
                            .map(|statement| {
                                crate::pg_name::drop_if_exists_notices(
                                    &statement.original_sql,
                                    context.as_ref(),
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        vec![]
                    };
                    let exec_started = std::time::Instant::now();
                    let execution = if let Some(query) = &portal.session_query {
                        self.session.execute(query, context.as_ref())
                    } else {
                        let catalog = if let Some(mut query) = portal.catalog.clone() {
                            query.refresh_execution_path(
                                self.session
                                    .effective_explicit_path(context.as_ref())
                                    .map_err(engine)?,
                            );
                            Some(query)
                        } else {
                            None
                        };
                        execute(portal.statement, &portal.args, catalog)
                            .map_err(|e| error("XX000", &e.to_string()))?
                    };
                    exec_duration = exec_started.elapsed();
                    let mut result = match execution {
                        Ok(result) => result,
                        Err(e) => {
                            context.finish_protocol_response(std::time::Duration::ZERO);
                            if command == "COMMIT"
                                && !context.in_transaction()
                                && cancel.is_some_and(CancellationToken::is_cancelled)
                            {
                                self.session.record_success(Some(command), context.as_ref());
                            }
                            self.session.error_detail = crate::pg_conn::temporal_error_detail(&e);
                            self.session.function_error_hint =
                                crate::pg_conn::temporal_error_hint(&e);
                            if let crate::conn::ConnError::PgFunction(function) = &e {
                                self.session.function_error_hint = function.hint;
                                self.session.error_detail = function.detail;
                            }
                            return Err(engine(e));
                        }
                    };
                    self.session.record_success(Some(command), context.as_ref());
                    // Constant evaluation may omit record-set fields. The original
                    // AST types remain fixed for parameter-free SQL.
                    if portal.args.is_empty()
                        && result.native_types.is_empty()
                        && result.columns.len() == portal.native_types.len()
                    {
                        result.native_types = portal.native_types.clone();
                        result.column_origins = portal.column_origins.clone();
                        result.columns = portal.columns.clone();
                    }
                    // Binding reparses literals in the shared kernel. Keep the
                    // prepared labels while still checking actual result types.
                    // Parameter-free unnamed expressions also have PG labels
                    // (?column?) rather than the kernel's literal-value labels.
                    if result.columns.len() == portal.columns.len() {
                        for (column, prepared) in result.columns.iter_mut().zip(&portal.columns) {
                            if portal.integer_parameters
                                || (portal.args.is_empty() && prepared.name == "?column?")
                            {
                                column.name.clone_from(&prepared.name);
                            }
                        }
                    }
                    if result.result_set.is_some() {
                        portal.stream = Some(result);
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            portal.stream_failed = true;
                            portal.close_stream();
                            return Err(error("57014", "Query execution was interrupted"));
                        }
                        *execute_telemetry = Some(ExecuteSendTelemetry {
                            _active_query: active_query,
                            query_started,
                            exec_duration,
                            encode_duration: std::time::Duration::ZERO,
                            payload: ExecuteSendPayload::StreamPortal {
                                portal_name: name,
                                limit,
                                prev_portal_result_bytes: current_portal_result_bytes,
                                base_without_portal_result,
                                max_portal_cached_bytes_per_conn: portal_budget
                                    .max_portal_cached_bytes_per_conn,
                                was_streaming: false,
                            },
                        });
                        return Ok(Vec::new());
                    }
                    source_rows_bytes = crate::pg_result::source_rows_memory_bytes(&result.rows);
                    let _source_guard = result_tracker.track_source_rows(source_rows_bytes);
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        if let Some(lifecycle) = &result.response_lifecycle {
                            lifecycle.finish();
                        }
                        context.finish_protocol_response(std::time::Duration::ZERO);
                        portal.close_stream();
                        return Err(error("57014", "Query execution was interrupted"));
                    }
                    let skip_portal_cache_budget =
                        matches!(command, "COMMIT" | "ROLLBACK") && !context.in_transaction();
                    if !skip_portal_cache_budget {
                        let min_rows_wire_bytes = if result.columns.is_empty() {
                            0
                        } else {
                            let min_row_wire =
                                7usize.saturating_add(result.columns.len().saturating_mul(4));
                            result.rows.len().saturating_mul(min_row_wire)
                        };
                        let min_completion_wire_bytes =
                            5usize.saturating_add(command.len()).saturating_add(1);
                        let min_portal_result_bytes =
                            min_rows_wire_bytes.saturating_add(min_completion_wire_bytes);
                        if base_without_portal_result.saturating_add(min_portal_result_bytes)
                            > portal_budget.max_portal_cached_bytes_per_conn
                        {
                            if let Some(lifecycle) = &result.response_lifecycle {
                                lifecycle.finish();
                            }
                            context.finish_protocol_response(std::time::Duration::ZERO);
                            portal.close_stream();
                            object_tracker.record_portal_cached_bytes_budget_rejection();
                            return Err(error(
                                "54000",
                                "portal cache exceeds maximum byte budget",
                            ));
                        }
                        let min_global_result_growth =
                            min_portal_result_bytes.saturating_sub(current_portal_result_bytes);
                        if min_global_result_growth > 0
                            && !object_tracker
                                .precheck_global_object_cache_bytes(min_global_result_growth)
                        {
                            if let Some(lifecycle) = &result.response_lifecycle {
                                lifecycle.finish();
                            }
                            context.finish_protocol_response(std::time::Duration::ZERO);
                            portal.close_stream();
                            return Err(error(
                                "54000",
                                "global object cache exceeds maximum byte budget",
                            ));
                        }
                    }
                    let output_budget = result_tracker.output_bounds_budget();
                    let cumulative_budget = result_tracker.cumulative_output_budget();
                    let encode_started = std::time::Instant::now();
                    let encoded = crate::pg_result::encode_formats_interval_with_cumulative_budget(
                        &result,
                        command,
                        &portal.formats,
                        crate::pg_result::interval_style(&result, context.as_ref())
                            .map_err(engine)?,
                        output_budget,
                        0,
                        cumulative_budget.max_cumulative_output_bytes,
                        Some(result_tracker.as_ref()),
                    )
                    .map_err(|e| error(crate::pg_result::encoding_sqlstate(&e), &e.to_string()));
                    encode_duration = encode_started.elapsed();
                    if let Some(lifecycle) = &result.response_lifecycle {
                        lifecycle.finish();
                    }
                    context.finish_protocol_response(std::time::Duration::ZERO);
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        portal.close_stream();
                        return Err(error("57014", "Query execution was interrupted"));
                    }
                    let (mut messages, cumulative_truncated) = match encoded? {
                        crate::pg_result::PgEncodedResultOutcome::Complete { messages, .. } => {
                            (messages, false)
                        }
                        crate::pg_result::PgEncodedResultOutcome::CumulativeExceeded {
                            prefix_messages,
                            ..
                        } => (prefix_messages, true),
                    };
                    portal.cumulative_truncated = cumulative_truncated;
                    encoded_messages_bytes =
                        crate::pg_result::encoded_messages_memory_bytes(&messages);
                    let encoded_guard =
                        result_tracker.track_encoded_messages(encoded_messages_bytes);
                    if messages.first().is_some_and(|m| m.0 == b'T') {
                        let metadata = messages.remove(0).1;
                        if portal.description.as_ref() != Some(&metadata) {
                            return Err(error(
                                "0A000",
                                "engine prepared and executed result metadata disagree",
                            ));
                        }
                    }
                    let mut prefix = if let Some(query) = &portal.session_query {
                        query.notices(context.as_ref())
                    } else {
                        Vec::new()
                    };
                    prefix.append(&mut utility_notices);
                    prefix.extend(self.session.take_database_notices());
                    prefix.extend(self.session.take_parameter_statuses());
                    prefix.append(&mut messages);
                    let new_portal_result_bytes = portal_messages_bytes(&prefix);
                    if !skip_portal_cache_budget {
                        if base_without_portal_result.saturating_add(new_portal_result_bytes)
                            > portal_budget.max_portal_cached_bytes_per_conn
                        {
                            drop(encoded_guard);
                            drop(prefix);
                            object_tracker.record_portal_cached_bytes_budget_rejection();
                            return Err(error(
                                "54000",
                                "portal cache exceeds maximum byte budget",
                            ));
                        }
                        let mut next_usage = self.accounted_objects;
                        next_usage.portal_result_bytes = next_usage
                            .portal_result_bytes
                            .saturating_sub(current_portal_result_bytes)
                            .saturating_add(new_portal_result_bytes);
                        next_usage.portal_cached_bytes = next_usage
                            .portal_cached_bytes
                            .saturating_sub(current_portal_result_bytes)
                            .saturating_add(new_portal_result_bytes);
                        if !object_tracker.try_apply_delta(self.accounted_objects, next_usage) {
                            drop(encoded_guard);
                            drop(prefix);
                            return Err(error(
                                "54000",
                                "global object cache exceeds maximum byte budget",
                            ));
                        }
                        let previous_portal_bytes = self.accounted_objects.portal_cached_bytes;
                        self.accounted_objects = next_usage;
                        // Release encoded_guard before adding portal_cached_bytes so
                        // peak active_total_materialized_bytes never double-counts ownership transfer.
                        drop(encoded_guard);
                        result_tracker.apply_portal_cached_delta(
                            previous_portal_bytes,
                            next_usage.portal_cached_bytes,
                        );
                    } else {
                        // Release encoded_guard as ownership transfers into portal.messages
                        // (accounted by sync_object_accounting in Extended::handle).
                        drop(encoded_guard);
                    }
                    portal.messages = Some(prefix);
                } else {
                    #[cfg(test)]
                    if portal.catalog.is_some() {
                        maybe_pause_catalog_portal_resume_barrier(&name, portal.offset, cancel);
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        portal.close_stream();
                        return Err(error("57014", "Query execution was interrupted"));
                    }
                }
                let cumulative_budget = result_tracker.cumulative_output_budget();
                let max_cumulative = cumulative_budget.max_cumulative_output_bytes;
                let pending_budget = result_tracker.pending_send_budget();
                let effective_chunk_limit = pending_budget.effective_chunk_limit();
                let output_budget = result_tracker.output_bounds_budget();
                let start = portal.offset;
                let slice_result = {
                    let messages = portal.messages.as_ref().unwrap();
                    let mut offset = start;
                    let mut rows = 0u32;
                    let mut cancelled = false;
                    let mut cumulative_bytes = portal.cumulative_output_bytes;
                    let mut deferred_error: Option<(crate::pg_result::PgOutputBoundKind, io::Error)> =
                        None;
                    while offset < messages.len() {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            cancelled = true;
                            break;
                        }
                        // PostgreSQL fetches RETURNING from a materialized portal.
                        // An exact-size fetch suspends even at the last stored row;
                        // the next Execute discovers EOF and completes with zero.
                        if portal.returning && limit != 0 && rows == limit {
                            break;
                        }
                        if messages[offset].0 == b'D' {
                            if limit != 0 && rows == limit {
                                break;
                            }
                            let frame_wire_bytes =
                                crate::pg_result::encoded_message_wire_bytes(&messages[offset].1);
                            match crate::pg_result::checked_cumulative_output_add_frame(
                                cumulative_bytes,
                                frame_wire_bytes,
                                max_cumulative,
                            ) {
                                Ok(next_cumulative) => {
                                    if let Err(err) =
                                        crate::pg_result::checked_pending_send_single_frame_bytes(
                                            frame_wire_bytes,
                                            pending_budget,
                                        )
                                    {
                                        deferred_error = Some((
                                            crate::pg_result::PgOutputBoundKind::PendingSend,
                                            err,
                                        ));
                                        break;
                                    }
                                    cumulative_bytes = next_cumulative;
                                    rows += 1;
                                }
                                Err(err) => {
                                    deferred_error = Some((
                                        crate::pg_result::PgOutputBoundKind::Cumulative,
                                        err,
                                    ));
                                    break;
                                }
                            }
                        } else if messages[offset].0 != b'C' {
                            let frame_wire_bytes =
                                crate::pg_result::encoded_message_wire_bytes(&messages[offset].1);
                            if let Err(err) =
                                crate::pg_result::checked_pending_send_single_frame_bytes(
                                    frame_wire_bytes,
                                    pending_budget,
                                )
                            {
                                deferred_error = Some((
                                    crate::pg_result::PgOutputBoundKind::PendingSend,
                                    err,
                                ));
                                break;
                            }
                        }
                        offset += 1;
                    }
                    if !cancelled
                        && deferred_error.is_none()
                        && offset == messages.len()
                        && portal.cumulative_truncated
                        && (limit == 0 || rows < limit)
                    {
                        deferred_error = Some((
                            crate::pg_result::PgOutputBoundKind::Cumulative,
                            crate::pg_result::output_cumulative_bound_error(
                                "PostgreSQL query output exceeds cumulative byte budget",
                            ),
                        ));
                    }
                    if cancelled {
                        None
                    } else {
                        // pquery.c PortalRun reports rows fetched by this Execute,
                        // including zero on a completed portal. Keep the stored result
                        // and write count intact; only protocol completion is per fetch.
                        let override_completion_body =
                            if portal.returning || portal.command == Some("SELECT") {
                                match portal.command {
                                    Some("SELECT") => Some(format!("SELECT {rows}\0").into_bytes()),
                                    Some("INSERT") => {
                                        Some(format!("INSERT 0 {rows}\0").into_bytes())
                                    }
                                    Some(command @ ("UPDATE" | "DELETE")) => {
                                        Some(format!("{command} {rows}\0").into_bytes())
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            };
                        let mut trailing_frame = if deferred_error.is_none() {
                            if offset < messages.len()
                                || (portal.cumulative_truncated && limit != 0 && rows == limit)
                            {
                                Some((b's', vec![]))
                            } else if offset == start {
                                messages.last().cloned()
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        // Validate frame wire bounds and single-frame pending-send bounds
                        // for all frames in `[start..offset]` plus any `trailing_frame`.
                        let mut total_slice_wire_bytes = 0usize;
                        let mut frame_bound_err: Option<io::Error> = None;
                        let mut checked_end = start;
                        for (tag, body) in &messages[start..offset] {
                            let eff_body: &[u8] = if *tag == b'C'
                                && let Some(override_body) = override_completion_body.as_deref()
                            {
                                override_body
                            } else {
                                body.as_slice()
                            };
                            if let Err(e) = crate::pg_result::checked_output_frame_wire_length(
                                eff_body.len(),
                                output_budget.max_output_frame_bytes,
                            ) {
                                frame_bound_err = Some(e);
                                break;
                            }
                            let wire_bytes = crate::pg_result::encoded_message_wire_bytes(eff_body);
                            if *tag == b'C'
                                && let Err(e) =
                                    crate::pg_result::checked_pending_send_single_frame_bytes(
                                        wire_bytes,
                                        pending_budget,
                                    )
                            {
                                deferred_error = Some((
                                    crate::pg_result::PgOutputBoundKind::PendingSend,
                                    e,
                                ));
                                trailing_frame = None;
                                break;
                            }
                            total_slice_wire_bytes =
                                total_slice_wire_bytes.saturating_add(wire_bytes);
                            checked_end += 1;
                        }
                        if frame_bound_err.is_none()
                            && deferred_error.is_none()
                            && let Some((tag, body)) = trailing_frame.as_ref()
                        {
                            let eff_body: &[u8] = if *tag == b'C'
                                && let Some(override_body) = override_completion_body.as_deref()
                            {
                                override_body
                            } else {
                                body.as_slice()
                            };
                            if let Err(e) = crate::pg_result::checked_output_frame_wire_length(
                                eff_body.len(),
                                output_budget.max_output_frame_bytes,
                            ) {
                                frame_bound_err = Some(e);
                            } else {
                                let wire_bytes =
                                    crate::pg_result::encoded_message_wire_bytes(eff_body);
                                if let Err(e) =
                                    crate::pg_result::checked_pending_send_single_frame_bytes(
                                        wire_bytes,
                                        pending_budget,
                                    )
                                {
                                    deferred_error = Some((
                                        crate::pg_result::PgOutputBoundKind::PendingSend,
                                        e,
                                    ));
                                    trailing_frame = None;
                                } else {
                                    total_slice_wire_bytes =
                                        total_slice_wire_bytes.saturating_add(wire_bytes);
                                }
                            }
                        }
                        Some((
                            checked_end,
                            rows,
                            cumulative_bytes,
                            deferred_error,
                            frame_bound_err,
                            override_completion_body,
                            trailing_frame,
                            total_slice_wire_bytes,
                        ))
                    }
                };
                let Some((
                    offset,
                    rows,
                    cumulative_bytes,
                    deferred_error,
                    frame_bound_err,
                    override_completion_body,
                    trailing_frame,
                    total_slice_wire_bytes,
                )) = slice_result
                else {
                    portal.close_stream();
                    return Err(error("57014", "Query execution was interrupted"));
                };
                if let Some(e) = frame_bound_err {
                    if let Some(kind) = crate::pg_result::output_bound_error_kind(&e) {
                        result_tracker.record_output_bound_rejection(kind);
                    }
                    return Err(error(
                        crate::pg_result::encoding_sqlstate(&e),
                        &e.to_string(),
                    ));
                }
                portal.cumulative_output_bytes = cumulative_bytes;
                result_tracker.record_cumulative_output_sample(cumulative_bytes);
                let has_binary_column = portal.formats.contains(&1);
                if let Some((kind, err)) = deferred_error {
                    result_tracker.record_output_bound_rejection(kind);
                    let err_tuple = (crate::pg_result::encoding_sqlstate(&err), err.to_string());
                    if offset == start {
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        return Err(err_tuple);
                    }
                    if total_slice_wire_bytes <= effective_chunk_limit {
                        let response = portal.messages.as_ref().unwrap()[start..offset].to_vec();
                        portal.cumulative_failed = true;
                        portal.stream_failed = true;
                        portal.messages = None;
                        portal.offset = 0;
                        let copied_slice_bytes =
                            crate::pg_result::encoded_messages_memory_bytes(&response);
                        let copied_guard = result_tracker.track_copied_slice(copied_slice_bytes);
                        *execute_telemetry = Some(ExecuteSendTelemetry {
                            _active_query: active_query,
                            query_started,
                            exec_duration,
                            encode_duration,
                            payload: ExecuteSendPayload::Owned {
                                portal_name: name,
                                send_guard: ExecuteSendGuard::Copied(copied_guard),
                                row_count: rows as usize,
                                has_binary_column,
                                source_rows_bytes,
                                encoded_messages_bytes,
                                copied_slice_bytes,
                                deferred_prefix_error: Some(err_tuple),
                            },
                        });
                        return Ok(response);
                    }
                    portal.cumulative_failed = true;
                    portal.stream_failed = true;
                    *execute_telemetry = Some(ExecuteSendTelemetry {
                        _active_query: active_query,
                        query_started,
                        exec_duration,
                        encode_duration,
                        payload: ExecuteSendPayload::PortalSlice {
                            portal_name: name,
                            start,
                            end: offset,
                            trailing_frame: None,
                            override_completion_body: None,
                            clear_portals_after_send: false,
                            clear_portal_messages_after_send: true,
                            row_count: rows as usize,
                            has_binary_column,
                            source_rows_bytes,
                            encoded_messages_bytes,
                            deferred_prefix_error: Some(err_tuple),
                        },
                    });
                    return Ok(Vec::new());
                }
                portal.offset = offset;
                let clear_after_end = matches!(portal.command, Some("COMMIT" | "ROLLBACK"));
                if total_slice_wire_bytes <= effective_chunk_limit {
                    let mut response = portal.messages.as_ref().unwrap()[start..offset].to_vec();
                    if let Some(trailing) = trailing_frame {
                        response.push(trailing);
                    }
                    if let Some(override_body) = override_completion_body {
                        for (tag, body) in &mut response {
                            if *tag == b'C' {
                                *body = override_body.clone();
                            }
                        }
                    }
                    let copied_slice_bytes =
                        crate::pg_result::encoded_messages_memory_bytes(&response);
                    let copied_guard = result_tracker.track_copied_slice(copied_slice_bytes);
                    if clear_after_end {
                        self.clear_portals_if_idle(context);
                    }
                    *execute_telemetry = Some(ExecuteSendTelemetry {
                        _active_query: active_query,
                        query_started,
                        exec_duration,
                        encode_duration,
                        payload: ExecuteSendPayload::Owned {
                            portal_name: name,
                            send_guard: ExecuteSendGuard::Copied(copied_guard),
                            row_count: rows as usize,
                            has_binary_column,
                            source_rows_bytes,
                            encoded_messages_bytes,
                            copied_slice_bytes,
                            deferred_prefix_error: None,
                        },
                    });
                    Ok(response)
                } else {
                    *execute_telemetry = Some(ExecuteSendTelemetry {
                        _active_query: active_query,
                        query_started,
                        exec_duration,
                        encode_duration,
                        payload: ExecuteSendPayload::PortalSlice {
                            portal_name: name,
                            start,
                            end: offset,
                            trailing_frame,
                            override_completion_body,
                            clear_portals_after_send: clear_after_end,
                            clear_portal_messages_after_send: false,
                            row_count: rows as usize,
                            has_binary_column,
                            source_rows_bytes,
                            encoded_messages_bytes,
                            deferred_prefix_error: None,
                        },
                    });
                    Ok(Vec::new())
                }
            }
            b'C' => {
                let kind = reader.take(1)?[0];
                let name = reader.string()?;
                reader.end()?;
                match kind {
                    b'S' => {
                        // Clients also close names whose Parse failed. PG Close
                        // succeeds for absent objects, allowing the next pipeline
                        // to proceed after Sync instead of starting another error.
                        // Drop dependent portals first so any live streaming result
                        // closes cleanly before releasing the engine statement handle.
                        self.portals.retain(|_, p| p.statement_name != name);
                        if let Some(statement) = self.statements.remove(&name) {
                            if statement.has_engine_handle() {
                                context
                                    .close_prepared_statement(statement.metadata.statement_id)
                                    .map_err(engine)?;
                            }
                        }
                    }
                    b'P' => {
                        self.portals.remove(&name);
                    }
                    _ => return Err(error("08P01", "invalid Close target")),
                }
                Ok(vec![(b'3', vec![])])
            }
            b'H' => {
                reader.end()?;
                Ok(vec![])
            }
            _ => unreachable!(),
        }
    }
}
// Use the canonical session worker's existing transaction controls. These
// internal controls have no frontend CommandComplete/ReadyForQuery response.
fn transaction_control(context: &Arc<dyn TiDBContext>, command: &str) -> Result<()> {
    let result = context.execute_query(command, false, &CancellationToken::new());
    if let Ok(results) = &result {
        for result in results {
            if let Some(lifecycle) = &result.response_lifecycle {
                lifecycle.finish();
            }
        }
    }
    context.finish_protocol_response(std::time::Duration::ZERO);
    result.map(|_| ()).map_err(engine)
}

// PostgreSQL's fixed result contract compares names and types, not origin IDs:
// another relation with the same row type is a valid reanalysis target.
fn result_shape(metadata: &PreparedMetadata, command: &str) -> Result<Option<Vec<u8>>> {
    let mut shape = metadata.clone();
    shape.column_origins.clear();
    shape.catalog_column_origins.clear();
    description(&shape, command)
}
fn description(metadata: &PreparedMetadata, command: &str) -> Result<Option<Vec<u8>>> {
    description_formats(metadata, &[], command)
}
fn description_formats(
    metadata: &PreparedMetadata,
    formats: &[usize],
    command: &str,
) -> Result<Option<Vec<u8>>> {
    description_formats_with_budget(
        metadata,
        formats,
        command,
        crate::pg_result::PgOutputBoundsBudget::default(),
        None,
    )
}
fn description_formats_with_budget(
    metadata: &PreparedMetadata,
    formats: &[usize],
    command: &str,
    budget: crate::pg_result::PgOutputBoundsBudget,
    tracker: Option<&crate::pg_result::PgResultMaterializationTracker>,
) -> Result<Option<Vec<u8>>> {
    if metadata.columns.is_empty() {
        return Ok(None);
    }
    let result = QueryResult {
        columns: metadata.columns.clone(),
        native_types: metadata.native_types.clone(),
        column_origins: metadata.column_origins.clone(),
        catalog_column_origins: metadata.catalog_column_origins.clone(),
        ..QueryResult::default()
    };
    let messages = crate::pg_result::encode_formats_interval_with_budget(
        &result,
        command,
        formats,
        Default::default(),
        budget,
        tracker,
    )
    .map_err(|e| error(crate::pg_result::encoding_sqlstate(&e), &e.to_string()))?;
    Ok(Some(messages[0].1.clone()))
}

/// Canonical int4 codec shared by ordinary Bind and result encoders.
/// Text is the existing engine transport; it includes all dimensions and bounds.
pub(crate) fn int4_array_text(bytes: &[u8]) -> Result<astersql_types::pg_array::PgArray> {
    array_text(bytes, 1007)
}

pub(crate) fn array_text(bytes: &[u8], oid: u32) -> Result<astersql_types::pg_array::PgArray> {
    array_text_with_context(bytes, oid, None)
}
fn array_text_with_context(
    bytes: &[u8],
    oid: u32,
    context: Option<astersql_types::pg_temporal::PgDateContext>,
) -> Result<astersql_types::pg_array::PgArray> {
    use astersql_types::pg_array::{PgArray, PgArrayElement, PgArrayTextError};
    PgArray::from_text_with(
        bytes,
        match oid {
            1021 => 700,
            1022 => 701,
            1231 => 1700,
            1001 => 17,
            1005 => 21,
            1182 => 1082,
            1183 => 1083,
            1115 => 1114,
            1185 => 1184,
            1187 => 1186,
            2951 => 2950,
            199 => 114,
            3807 => 3802,
            1016 => 20,
            1000 => 16,
            1009 => 25,
            1015 => 1043,
            1014 => 1042,
            _ => 23,
        },
        -1,
        b',',
        |text, _| {
            if oid == 1021 {
                let scalar = parameter(700, Some(text.as_bytes()))?;
                Ok(PgArrayElement::Float4(u32::from_le_bytes(
                    scalar.value.try_into().unwrap(),
                )))
            } else if oid == 1022 {
                let scalar = parameter(701, Some(text.as_bytes()))?;
                Ok(PgArrayElement::Float8(u64::from_le_bytes(
                    scalar.value.try_into().unwrap(),
                )))
            } else if oid == 1231 {
                let scalar = parameter(1700, Some(text.as_bytes()))?;
                Ok(PgArrayElement::Numeric(
                    std::str::from_utf8(&scalar.value).unwrap().parse().unwrap(),
                ))
            } else if oid == 1001 {
                Ok(PgArrayElement::Bytea(
                    parameter(17, Some(text.as_bytes()))?.value,
                ))
            } else if oid == 3807 {
                let scalar = parameter(3802, Some(text.as_bytes()))?;
                astersql_types::pg_jsonb::PgJsonb::from_bytes(&scalar.value)
                    .map(PgArrayElement::Jsonb)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 199 {
                let scalar = parameter(114, Some(text.as_bytes()))?;
                astersql_types::pg_json::PgJson::from_bytes(&scalar.value)
                    .map(PgArrayElement::Json)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 2951 {
                text.parse::<astersql_types::pg_uuid::PgUuid>()
                    .map(PgArrayElement::Uuid)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 1187 {
                text.parse::<astersql_types::pg_temporal::PgInterval>()
                    .map(PgArrayElement::Interval)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 1185 {
                text.parse::<astersql_types::pg_temporal::PgTimestampTz>()
                    .map(PgArrayElement::Timestamptz)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 1115 {
                context
                    .map_or_else(
                        || text.parse::<astersql_types::pg_temporal::PgTimestamp>(),
                        |context| {
                            astersql_types::pg_temporal::PgTimestamp::parse_with_context(
                                text, context,
                            )
                        },
                    )
                    .map(PgArrayElement::Timestamp)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 1183 {
                text.parse::<astersql_types::pg_temporal::PgTime>()
                    .map(PgArrayElement::Time)
                    .map_err(|e| (e.sqlstate(), e.to_string()))
            } else if oid == 1182 {
                context
                    .map_or_else(
                        || text.parse::<astersql_types::pg_temporal::PgDate>(),
                        |context| {
                            astersql_types::pg_temporal::PgDate::parse_with_context(text, context)
                        },
                    )
                    .map(PgArrayElement::Date)
                    .map_err(|e| error(e.sqlstate(), &e.to_string()))
            } else if oid == 1016 {
                let scalar = parameter(20, Some(text.as_bytes()))?;
                Ok(PgArrayElement::Int8(i64::from_le_bytes(
                    scalar.value.try_into().unwrap(),
                )))
            } else if oid == 1005 {
                let scalar = parameter(21, Some(text.as_bytes()))?;
                Ok(PgArrayElement::Int2(i16::from_le_bytes(
                    scalar.value.try_into().unwrap(),
                )))
            } else if oid == 1000 {
                let scalar = parameter(16, Some(text.as_bytes()))?;
                Ok(PgArrayElement::Bool(scalar.value[0] != 0))
            } else if matches!(oid, 1009 | 1014 | 1015) {
                let scalar = parameter(
                    match oid {
                        1014 => 1042,
                        1015 => 1043,
                        _ => 25,
                    },
                    Some(text.as_bytes()),
                )?;
                Ok(PgArrayElement::Text(
                    String::from_utf8(scalar.value).unwrap(),
                ))
            } else {
                astersql_expression::pg_cast_int4(Some(text))
                    .map(|v| PgArrayElement::Int4(v.unwrap()))
                    .map_err(|e| error(e.sqlstate(), &e.to_string()))
            }
        },
    )
    .map_err(|failure| match &failure {
        PgArrayTextError::Element(e) => e.clone(),
        _ => error(failure.sqlstate().unwrap_or("XX000"), &failure.to_string()),
    })
}
