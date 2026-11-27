// Copyright 2026 AsterSQL.
//! PostgreSQL query adaptation and engine-derived text/binary result encoding.
use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
use crate::pg_conn::write_message;
use astersql_parser_ast as ast;
use std::io;

fn parser_error(message: String) -> (&'static str, String) {
    let state = if message == "PostgreSQL float precision must be between 1 and 53"
        || message == "PostgreSQL TIMESTAMPTZ precision must not be negative"
        || message == "PostgreSQL INTERVAL precision must not be negative"
    {
        "22023"
    } else {
        "42601"
    };
    (state, message)
}

/// Preserve TIME declaration diagnostics from the real parser at Query/Parse,
/// before adapters or binding parse the statement again. Other syntax failures
/// keep their existing owner and error-position handling.
pub(crate) fn time_precision_diagnostics(
    sql: &str,
) -> Result<Vec<(u8, Vec<u8>)>, (&'static str, String)> {
    let warnings = match astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL)
        .ParseSQL(sql, &[])
    {
        Ok((_, warnings)) => warnings,
        Err(error) if error.to_string() == "signed TIME precision is not valid syntax" => {
            // Syntax precedes Bind/parameter-count validation, including when
            // the client supplied an unused parameter OID for invalid SQL.
            return Err(("42601", error.to_string()));
        }
        Err(error)
            if matches!(
                error.to_string().as_str(),
                "PostgreSQL TIMESTAMPTZ precision must not be negative"
                    | "PostgreSQL INTERVAL precision must not be negative"
            ) =>
        {
            return Err(("22023", error.to_string()));
        }
        Err(_) => return Ok(Vec::new()),
    };
    Ok(warnings
        .into_iter()
        .filter_map(|warning| {
            let message = warning.to_string();
            if !message.starts_with("PostgreSQL TIME precision reduced to 6")
                && !message.starts_with("PostgreSQL TIMESTAMP precision reduced to 6")
                && !message.starts_with("PostgreSQL TIMESTAMPTZ precision reduced to 6")
                && !message.starts_with("PostgreSQL INTERVAL precision reduced to 6")
            {
                return None;
            }
            let mut body = b"SWARNING\0VWARNING\0C22023\0M".to_vec();
            body.extend_from_slice(message.as_bytes());
            body.extend_from_slice(&[0, 0]);
            Some((b'N', body))
        })
        .collect())
}

/// Recognize the PostgreSQL startup-time probe before the canonical SQL parser.
/// Its epoch value is fixed at PG service startup, shared by every connection.
pub(crate) fn adapt_session_query(
    sql: &str,
    startup_epoch_micros: u128,
) -> Result<std::borrow::Cow<'_, str>, (&'static str, String)> {
    let Some(startup) = startup_time_query(sql, startup_epoch_micros) else {
        return adapt_query(sql);
    };
    adapt_query(&startup).map(|query| std::borrow::Cow::Owned(query.into_owned()))
}

fn startup_time_query(sql: &str, startup_epoch_micros: u128) -> Option<String> {
    // Match SQL tokens rather than deleting whitespace or searching substrings:
    // quoted literals and lookalike identifiers must never become functions.
    fn token<'a>(remaining: &mut &'a str, expected: &str) -> Option<()> {
        let input = remaining.trim_start();
        let head = input.get(..expected.len())?;
        let matches = if expected.starts_with('\'') {
            head == expected
        } else {
            head.eq_ignore_ascii_case(expected)
        };
        if !matches {
            return None;
        }
        let tail = &input[expected.len()..];
        if expected
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
            && tail
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            return None;
        }
        *remaining = tail;
        Some(())
    }
    let mut remaining = sql;
    for expected in [
        "select",
        "round",
        "(",
        "extract",
        "(",
        "epoch",
        "from",
        "pg_postmaster_start_time",
        "(",
        ")",
        "at",
        "time",
        "zone",
        "'UTC'",
        ")",
        ")",
    ] {
        token(&mut remaining, expected)?;
    }
    // Keep aliases and any trailing clauses for ordinary parser validation;
    // multi-statement requests are still rejected by the PG command gate.
    let suffix = remaining.trim_start();
    let suffix = if suffix.is_empty() || suffix == ";" {
        " AS round"
    } else {
        remaining
    };
    let seconds = startup_epoch_micros / 1_000_000;
    let micros = startup_epoch_micros % 1_000_000;
    // PostgreSQL ROUND(numeric) rounds a positive half away from zero. Keep
    // integer arithmetic here and a decimal literal so Describe and Execute
    // both derive numeric metadata without a shared-engine function fallback.
    let rounded = seconds + u128::from(micros >= 500_000);
    Some(format!("SELECT {rounded}.0{suffix}"))
}

/// Adapt PostgreSQL catalog identity projections at the PG boundary only.
/// AST field offsets keep strings, quoted/qualified columns and aliases intact;
/// DATABASE() obtains the current database from the canonical session at execution.
pub(crate) fn adapt_query(sql: &str) -> Result<std::borrow::Cow<'_, str>, (&'static str, String)> {
    if !sql.to_ascii_lowercase().contains("current_catalog") {
        return Ok(std::borrow::Cow::Borrowed(sql));
    }
    let (statements, _) = astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL)
        .ParseSQL(sql, &[])
        .map_err(|error| {
            if error
                .downcast_ref::<astersql_parser::PostgreSQLCapabilityError>()
                .is_some()
            {
                ("0A000", error.to_string())
            } else {
                parser_error(error.to_string())
            }
        })?;
    struct CatalogProjection<'a> {
        sql: &'a str,
        replacements: std::collections::BTreeMap<usize, &'static str>,
    }
    impl ast::Visitor for CatalogProjection<'_> {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            if let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() {
                for field in &select.Fields.Fields {
                    let Some(ast::ExprNode {
                        Kind: ast::ExprKind::Column(column),
                        ..
                    }) = &field.Expr
                    else {
                        continue;
                    };
                    if column.Schema.L.is_empty()
                        && column.Table.L.is_empty()
                        && column.Name.L == "current_catalog"
                        && self
                            .sql
                            .get(field.Offset..field.Offset + "current_catalog".len())
                            .is_some_and(|text| text.eq_ignore_ascii_case("current_catalog"))
                    {
                        self.replacements.insert(
                            field.Offset,
                            if field.AsName.L.is_empty() {
                                "CURRENT_DATABASE() AS current_catalog"
                            } else {
                                "CURRENT_DATABASE()"
                            },
                        );
                    }
                }
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }
    let mut visitor = CatalogProjection {
        sql,
        replacements: Default::default(),
    };
    for statement in &statements {
        statement.accept(&mut visitor);
    }
    if visitor.replacements.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(sql));
    }
    let mut output = String::with_capacity(sql.len());
    let mut previous = 0;
    for (offset, replacement) in visitor.replacements {
        output.push_str(&sql[previous..offset]);
        output.push_str(replacement);
        previous = offset + "current_catalog".len();
    }
    output.push_str(&sql[previous..]);
    Ok(std::borrow::Cow::Owned(output))
}

/// Parse before execution: a batched engine error cannot preserve prior results.
/// No SQL rewriting or multi-statement partial-success claims are permitted.
pub(crate) fn command(sql: &str) -> Result<Option<&'static str>, (&'static str, String)> {
    command_for_phase(sql, false).map(|plan| plan.command)
}

/// Analysis plan for PostgreSQL extended-protocol Prepare.
///
/// A conflict clause remains attached to the prepared statement for the later
/// execution gate. `analysis_sql` exists only so the shared engine can produce
/// ordinary read-only parameter and result metadata for the INSERT itself.
pub(crate) struct PrepareCommand {
    pub command: Option<&'static str>,
    pub returning: bool,
    pub postgresql_conflict: Option<ast::PostgreSQLConflictClause>,
    pub analysis_sql: Option<String>,
}

/// Preparing RETURNING binds metadata without executing DML.
pub(crate) fn prepare_command(sql: &str) -> Result<PrepareCommand, (&'static str, String)> {
    command_for_phase(sql, true)
}

pub(crate) fn supported_conflict_action(clause: &ast::PostgreSQLConflictClause) -> bool {
    (clause.Action == ast::PostgreSQLConflictAction::DoNothing
        || (clause.Action == ast::PostgreSQLConflictAction::DoUpdate
            && clause.Target != ast::PostgreSQLConflictTarget::Any
            && !clause.UpdateAssignments.is_empty()))
        && (clause.Target == ast::PostgreSQLConflictTarget::Any
            || (clause.Target == ast::PostgreSQLConflictTarget::Constraint
                && clause.Constraint.is_some())
            || (clause.Target == ast::PostgreSQLConflictTarget::Inference
                && !clause.Elements.is_empty()
                && clause.Elements.iter().all(|element| {
                    element.Expr.is_none()
                        && element.Column.is_some()
                        && element.Length == -1
                        && !element.Desc
                })))
        && clause.Predicate.is_none()
}

fn command_for_phase(sql: &str, prepare: bool) -> Result<PrepareCommand, (&'static str, String)> {
    crate::pg_sql::check_returning_aliases(sql)?;
    crate::pg_name::check_native_index_options(sql)?;
    let (statements, _) = astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL)
        .ParseSQL(sql, &[])
        .map_err(|error| {
            if error
                .downcast_ref::<astersql_parser::PostgreSQLCapabilityError>()
                .is_some()
            {
                ("0A000", error.to_string())
            } else {
                parser_error(error.to_string())
            }
        })?;
    if statements.is_empty() {
        return Ok(PrepareCommand {
            command: None,
            returning: false,
            postgresql_conflict: None,
            analysis_sql: None,
        });
    }
    if statements.len() != 1 {
        return Err((
            "0A000",
            "multiple statements in one Query are not supported".into(),
        ));
    }
    let node = statements[0].as_any();
    let mut postgresql_conflict = None;
    let tag = if node.is::<ast::SelectStmt>() || node.is::<ast::SetOprStmt>() {
        "SELECT"
    } else if let Some(insert) = node.downcast_ref::<ast::InsertStmt>() {
        if insert.IsReplace {
            return Err(("0A000", "REPLACE is not a PostgreSQL command".into()));
        }
        postgresql_conflict = insert.PostgreSQLConflict.clone();
        if postgresql_conflict
            .as_ref()
            .is_some_and(|clause| !supported_conflict_action(clause))
            && !prepare
        {
            return Err((
                "0A000",
                "PostgreSQL ON CONFLICT is unsupported by the shared executor".into(),
            ));
        }
        "INSERT"
    } else if let Some(update) = node.downcast_ref::<ast::UpdateStmt>() {
        if update.From.is_some() {
            return Err((
                "0A000",
                "PostgreSQL UPDATE FROM is unsupported by the shared executor".into(),
            ));
        }
        "UPDATE"
    } else if let Some(delete) = node.downcast_ref::<ast::DeleteStmt>() {
        if delete.Using.is_some() {
            return Err((
                "0A000",
                "PostgreSQL DELETE USING is unsupported by the shared executor".into(),
            ));
        }
        "DELETE"
    } else if let Some(index) = node.downcast_ref::<ast::CreateIndexStmt>() {
        if index
            .IndexPartSpecifications
            .iter()
            .any(|part| part.Expr.is_some())
        {
            return Err((
                "0A000",
                "PostgreSQL expression index facts are unavailable".into(),
            ));
        }
        "CREATE INDEX"
    } else if node.is::<ast::CreateViewStmt>() {
        "CREATE VIEW"
    } else if node.is::<ast::CreateTableStmt>() {
        "CREATE TABLE"
    } else if let Some(drop) = node.downcast_ref::<ast::DropTableStmt>() {
        if drop.IsView {
            "DROP VIEW"
        } else {
            "DROP TABLE"
        }
    } else if node.is::<ast::CreateDatabaseStmt>() {
        "CREATE DATABASE"
    } else if node.is::<ast::DropDatabaseStmt>() {
        "DROP DATABASE"
    } else if let Some(alter) = node.downcast_ref::<ast::AlterTableStmt>() {
        if alter.Specs.len() == 1 && alter.Specs[0].Tp == ast::AlterTableType::RenameIndex {
            "ALTER INDEX"
        } else {
            "ALTER TABLE"
        }
    } else if node.is::<ast::DropIndexStmt>() {
        "DROP INDEX"
    } else if node.is::<ast::RenameTableStmt>() {
        // Produced by the bounded ALTER VIEW adapter; raw RENAME is gated there.
        "ALTER VIEW"
    } else if node.is::<ast::TruncateTableStmt>() {
        "TRUNCATE TABLE"
    } else if node.is::<ast::BeginStmt>() {
        "BEGIN"
    } else if node.is::<ast::CommitStmt>() {
        "COMMIT"
    } else if let Some(rollback) = node.downcast_ref::<ast::RollbackStmt>() {
        if !rollback.SavepointName.is_empty() {
            return Err((
                "0A000",
                "PostgreSQL savepoint recovery is unsupported".into(),
            ));
        }
        "ROLLBACK"
    } else if node.is::<ast::SavepointStmt>() || node.is::<ast::ReleaseSavepointStmt>() {
        // The shared executor cannot provide PostgreSQL subtransaction recovery.
        // Reject before reporting success or allowing a partial rollback to be
        // classified as the full transaction recovery command.
        return Err(("0A000", "PostgreSQL savepoints are unsupported".into()));
    } else if node.is::<ast::SetRoleStmt>() || node.is::<ast::SetStmt>() {
        "SET"
    } else {
        return Err((
            "0A000",
            "unsupported PostgreSQL simple-query command".into(),
        ));
    };
    let returning = node
        .downcast_ref::<ast::InsertStmt>()
        .is_some_and(|insert| !insert.Returning.is_empty())
        || node
            .downcast_ref::<ast::UpdateStmt>()
            .is_some_and(|update| !update.Returning.is_empty())
        || node
            .downcast_ref::<ast::DeleteStmt>()
            .is_some_and(|delete| !delete.Returning.is_empty());
    let analysis_sql = if let Some(conflict) = &postgresql_conflict {
        let (start, end) = conflict.SourceSpan;
        if start >= end || sql.get(start..end) != Some(conflict.OriginalText.as_str()) {
            return Err((
                "0A000",
                "invalid PostgreSQL conflict-clause source span".into(),
            ));
        }
        let before = sql.get(..start).ok_or_else(|| {
            (
                "0A000",
                "invalid PostgreSQL conflict-clause source span".into(),
            )
        })?;
        let after = sql.get(end..).ok_or_else(|| {
            (
                "0A000",
                "invalid PostgreSQL conflict-clause source span".into(),
            )
        })?;
        Some(format!("{before}{after}"))
    } else {
        None
    };
    Ok(PrepareCommand {
        command: Some(tag),
        returning,
        postgresql_conflict,
        analysis_sql,
    })
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn count(n: usize) -> io::Result<i16> {
    i16::try_from(n).map_err(|_| invalid("too many PostgreSQL result fields"))
}
fn length(n: usize) -> io::Result<i32> {
    i32::try_from(n).map_err(|_| invalid("PostgreSQL result field exceeds maximum length"))
}
// Private PG catalog codes must be distinct from native engine type codes.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum CatalogColumnType {
    VarcharArray = 215, // Native TypePgName uses 221.
    Xid = 216,
    Regproc = 217, // Native DECIMAL already uses 246.
    // Only NULL (all-IN) mode arrays are exposed by the bounded pg_proc provider.
    NameArray = 218,
    InternalCharArray = 219,
    InternalChar = 230,
    Oid = 231,
    Regclass = 232,
    Int2Array = 233,
    Int4Array = 234,
    OidArray = 235,
    TextArray = 236,
    Int2Vector = 237,
    Int8Array = 238,
    OidVector = 239,
    Char = 240,
    AclArray = 241,
    Name = 242,
    PgNodeTree = 243,
    Varchar = 244,
    YesOrNo = 245,
}
impl CatalogColumnType {
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            215 => Self::VarcharArray,
            216 => Self::Xid,
            217 => Self::Regproc,
            218 => Self::NameArray,
            219 => Self::InternalCharArray,
            230 => Self::InternalChar,
            231 => Self::Oid,
            232 => Self::Regclass,
            233 => Self::Int2Array,
            234 => Self::Int4Array,
            235 => Self::OidArray,
            236 => Self::TextArray,
            237 => Self::Int2Vector,
            238 => Self::Int8Array,
            239 => Self::OidVector,
            240 => Self::Char,
            241 => Self::AclArray,
            242 => Self::Name,
            243 => Self::PgNodeTree,
            244 => Self::Varchar,
            245 => Self::YesOrNo,
            _ => return None,
        })
    }
    fn wire_type(self) -> (u32, i16) {
        match self {
            Self::VarcharArray => (1015, -1),
            Self::NameArray => (1003, -1),
            Self::InternalCharArray => (1002, -1),
            Self::InternalChar => (18, 1),
            Self::Name => (19, 64),
            Self::PgNodeTree => (194, -1),
            Self::Varchar | Self::YesOrNo => (1043, -1),
            Self::Char => (1042, -1),
            Self::AclArray => (1034, -1),
            Self::Xid => (28, 4),
            Self::Oid => (26, 4),
            Self::Regclass => (2205, 4),
            Self::Regproc => (24, 4),
            Self::Int2Array => (1005, -1),
            Self::Int4Array => (1007, -1),
            Self::OidArray => (1028, -1),
            Self::TextArray => (1009, -1),
            Self::Int2Vector => (22, -1),
            Self::Int8Array => (1016, -1),
            Self::OidVector => (30, -1),
        }
    }
}
/// PostgreSQL metadata derived only from the engine type, never cell contents.
fn pg_type(column: &ColumnInfo, native: Option<&NativeType>) -> io::Result<(u32, i16)> {
    if let Some(oid) = native.and_then(|native| native.postgresql_text_oid) {
        return Ok((oid, -1));
    }
    if native.is_some_and(|native| native.postgresql_record_fields.is_some()) {
        return Ok((2249, -1));
    }
    if let Some(element) = native.and_then(|native| native.postgresql_array_element) {
        return Ok((element.array_oid(), -1));
    }
    let code = native.map_or(column.column_type, |t| t.code);
    let flags = native.map_or(column.flags as usize, |t| t.flags);
    if flags & astersql_parser_mysql::r#type::IsBooleanFlag != 0 {
        return Ok((16, 1));
    }
    if let Some(kind) = CatalogColumnType::from_code(code) {
        return Ok(kind.wire_type());
    }
    let unsigned = flags & astersql_parser_mysql::r#type::UnsignedFlag != 0;
    Ok(match code {
        1 => (21, 2), // tinyint fits int2, including unsigned
        2 if unsigned => (23, 4),
        2 => (21, 2),
        3 if unsigned => (20, 8),
        3 | 9 => (23, 4),
        8 if unsigned => (1700, -1), // preserve the full uint64 range
        8 => (20, 8),
        0 | 246 => (1700, -1),
        4 => (700, 4),
        5 => (701, 8),
        6 => (25, -1), // NULL has no stronger engine type
        astersql_parser_mysql::r#type::TypePgTimestampTz => (1184, 8),
        astersql_parser_mysql::r#type::TypePgInterval => (1186, 16),
        astersql_parser_mysql::r#type::TypePgInt4Range => (3904, -1),
        astersql_parser_mysql::r#type::TypePgNumRange => (3906, -1),
        astersql_parser_mysql::r#type::TypePgName => (19, 64),
        astersql_parser_mysql::r#type::TypePgRegtype => (2206, 4),
        astersql_parser_mysql::r#type::TypePgUuid => (2950, 16),
        astersql_parser_mysql::r#type::TypePgJson => (114, -1),
        astersql_parser_mysql::r#type::TypePgJsonb => (3802, -1),
        7 | 12 => (1114, 8), // native wall-clock timestamp, no invented timezone
        10 | 14 => (1082, 4),
        11 => (1083, 8),
        13 => (21, 2),
        15 | 253 | 254 | 249..=252 if column.charset == 63 => (17, -1),
        15 | 253 | 254 | 249..=252 => (25, -1),
        _ => return Err(invalid("unsupported engine result type")),
    })
}
use astersql_types::pg_array::float_text;

fn value_text(value: &Value, oid: u32) -> io::Result<Option<Vec<u8>>> {
    if oid == 28 {
        return match value {
            Value::Null => Ok(None),
            Value::Signed(n) => u32::try_from(*n)
                .map(|n| Some(n.to_string().into_bytes()))
                .map_err(|_| invalid("xid out of range")),
            Value::Unsigned(n) => u32::try_from(*n)
                .map(|n| Some(n.to_string().into_bytes()))
                .map_err(|_| invalid("xid out of range")),
            _ => Err(invalid(
                "xid requires an unsigned four-byte integer carrier",
            )),
        };
    }
    if oid == 24 {
        return match value {
            Value::Null => Ok(None),
            Value::Signed(oid) => Ok(Some(
                crate::pg_catalog::registered_function_name(*oid)
                    .map_or_else(|| oid.to_string(), str::to_owned)
                    .into_bytes(),
            )),
            _ => Err(invalid("regproc requires its OID carrier")),
        };
    }
    if oid == 2206 {
        return match value {
            Value::Null => Ok(None),
            Value::Text(text) => text
                .parse::<u32>()
                .map(|oid| Some(astersql_types::field::ast::PostgreSQLTypeName(oid).into_bytes()))
                .map_err(|_| invalid("invalid regtype OID")),
            _ => Err(invalid("regtype requires its OID carrier")),
        };
    }

    if let Value::Bytes(bytes) = value {
        if oid == 700 {
            let bits = astersql_types::pg_array::float4_binary_input(bytes)
                .map_err(|(_, m)| invalid(m))?;
            return Ok(Some(
                astersql_types::pg_array::float4_text(bits).into_bytes(),
            ));
        }
        if oid == 1021 {
            return astersql_types::pg_array::PgArray::float4_from_binary(bytes)
                .map_err(|e| invalid(&e.to_string()))?
                .to_text(b',')
                .map(|s| Some(s.into_bytes()))
                .map_err(|e| invalid(&e.to_string()));
        }
        if oid == 701 {
            let bits = astersql_types::pg_array::float8_binary_input(bytes)
                .map_err(|(_, m)| invalid(m))?;
            return Ok(Some(
                astersql_types::pg_array::float8_text(bits).into_bytes(),
            ));
        }
        if oid == 1022 {
            return astersql_types::pg_array::PgArray::float8_from_binary(bytes)
                .map_err(|e| invalid(&e.to_string()))?
                .to_text(b',')
                .map(|s| Some(s.into_bytes()))
                .map_err(|e| invalid(&e.to_string()));
        }
    }
    if matches!(
        oid,
        1000 | 1001
            | 1005
            | 1007
            | 1009
            | 1014
            | 1015
            | 1182
            | 1183
            | 1115
            | 1185
            | 1187
            | 2951
            | 199
            | 3807
            | 1016
            | 1021
            | 1022
            | 1231
    ) {
        return match value {
            Value::Null => Ok(None),
            Value::Text(text) if oid == 1185 => {
                // Validate through the instant codec, preserving the session's display offsets.
                typed_array_result(text.as_bytes(), oid)
                    .map_err(|(_, message)| invalid(&message))?;
                Ok(Some(text.as_bytes().to_vec()))
            }
            Value::Text(text) => typed_array_result(text.as_bytes(), oid)
                .map_err(|(_, message)| invalid(&message))?
                .to_text(b',')
                .map(|text| Some(text.into_bytes()))
                .map_err(|error| invalid(&error.to_string())),
            _ => Err(invalid("array result requires its canonical text carrier")),
        };
    }
    if oid == 3904 {
        return match value {
            Value::Null => Ok(None),
            Value::Text(text) => text
                .parse::<astersql_types::pg_int4range::PgInt4Range>()
                .map(|r| Some(r.to_string().into_bytes()))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            _ => Err(invalid("int4range result requires its canonical carrier")),
        };
    }
    if oid == 3906 {
        return match value {
            Value::Null => Ok(None),
            Value::Text(text) => text
                .parse::<astersql_types::pg_numrange::PgNumRange>()
                .map(|r| Some(r.to_string().into_bytes()))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            _ => Err(invalid("numrange result requires its canonical carrier")),
        };
    }
    if oid == 3802 {
        return match value {
            Value::Null => Ok(None),
            Value::Text(text) => astersql_types::pg_jsonb::PgJsonb::from_bytes(text.as_bytes())
                .map(|json| Some(json.as_bytes().to_vec()))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            _ => Err(invalid("JSONB result requires its canonical text carrier")),
        };
    }
    if oid == 114 {
        return match value {
            Value::Null => Ok(None),
            Value::Text(text) => astersql_types::pg_json::PgJson::from_bytes(text.as_bytes())
                .map(|json| Some(json.as_bytes().to_vec()))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            _ => Err(invalid("JSON result requires its original text carrier")),
        };
    }
    let text = match value {
        Value::Null => return Ok(None),
        Value::Text(s) if oid == 700 || oid == 701 => {
            let value = if oid == 700 {
                let wide = s
                    .parse::<f64>()
                    .map_err(|_| invalid("invalid engine float4 value"))?;
                let narrow = s
                    .parse::<f32>()
                    .map_err(|_| invalid("invalid engine float4 value"))?;
                if wide.is_finite() && (!narrow.is_finite() || (wide != 0.0 && narrow == 0.0)) {
                    return Err(invalid("engine float4 value out of range"));
                }
                f64::from(narrow)
            } else {
                s.parse::<f64>()
                    .map_err(|_| invalid("invalid engine float8 value"))?
            };
            return value_text(&Value::Float(value), oid);
        }
        Value::Text(s) => s.clone(),
        Value::Signed(n) => n.to_string(),
        Value::Unsigned(n) => n.to_string(),
        Value::Float(n) if n.is_nan() => "NaN".into(),
        Value::Float(n) if *n == f64::INFINITY => "Infinity".into(),
        Value::Float(n) if *n == f64::NEG_INFINITY => "-Infinity".into(),
        Value::Float(n) if oid == 700 || oid == 701 => {
            // Format at the declared width; widening binary32 before formatting
            // exposes digits that are not part of the real value's text identity.
            if oid == 700 {
                let narrow = *n as f32;
                if n.is_finite() && (!narrow.is_finite() || (*n != 0.0 && narrow == 0.0)) {
                    return Err(invalid("engine float4 value out of range"));
                }
            }
            float_text(*n, oid == 700)
        }
        Value::Float(n) => n.to_string(),
        Value::Bytes(bytes) if oid == 17 => {
            return Ok(Some(bytea(bytes)));
        }
        Value::Bytes(_) => return Err(invalid("binary value without binary engine type")),
    };
    if oid == 17 {
        return Ok(Some(bytea(text.as_bytes())));
    }
    let text = match oid {
        16 => match text.as_str() {
            "1" | "true" | "t" => "t".to_owned(),
            "0" | "false" | "f" => "f".to_owned(),
            _ => return Err(invalid("invalid engine boolean value")),
        },
        // MySQL accepts zero dates and extended/negative TIME durations;
        // PostgreSQL date/time input does not. Reject rather than changing values.
        1082 => text
            .parse::<astersql_types::pg_temporal::PgDate>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_string(),
        2950 => text
            .parse::<astersql_types::pg_uuid::PgUuid>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_string(),
        1186 => text
            .parse::<astersql_types::pg_temporal::PgInterval>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_string(),
        1184 => {
            text.parse::<astersql_types::pg_temporal::PgTimestampTz>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            text
        }
        1114 => text
            .parse::<astersql_types::pg_temporal::PgTimestamp>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_string(),
        1083 => text
            .parse::<astersql_types::pg_temporal::PgTime>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_string(),
        _ => text,
    };
    if text.contains('\0') {
        return Err(invalid("PostgreSQL text cannot contain NUL"));
    }
    Ok(Some(text.into_bytes()))
}
/// Parse the canonical record text carrier using its independent typed layout.
/// Quoted empty fields are values; unquoted empty fields are SQL NULL.
fn record_binary(
    text: &str,
    fields: &[astersql_session::runtime::PostgreSQLRecordField],
) -> io::Result<Vec<u8>> {
    let chars = text.chars().collect::<Vec<_>>();
    if chars.first() != Some(&'(') || chars.last() != Some(&')') {
        return Err(invalid("invalid record value"));
    }
    let mut at = 1;
    let mut values = Vec::new();
    loop {
        let quoted = chars.get(at) == Some(&'"');
        let mut value = String::new();
        if quoted {
            at += 1;
            loop {
                match chars.get(at).copied() {
                    Some('"') if chars.get(at + 1) == Some(&'"') => {
                        value.push('"');
                        at += 2;
                    }
                    Some('"') => {
                        at += 1;
                        break;
                    }
                    Some('\\') => {
                        at += 1;
                        value.push(
                            *chars
                                .get(at)
                                .ok_or_else(|| invalid("invalid record escape"))?,
                        );
                        at += 1;
                    }
                    Some(ch) => {
                        value.push(ch);
                        at += 1;
                    }
                    None => return Err(invalid("unclosed record field")),
                }
            }
        } else {
            while let Some(ch) = chars.get(at).copied() {
                if ch == ',' || ch == ')' {
                    break;
                }
                value.push(ch);
                at += 1;
            }
        }
        values.push(if !quoted && value.is_empty() {
            None
        } else {
            Some(value)
        });
        match chars.get(at) {
            Some(',') => at += 1,
            Some(')') if at + 1 == chars.len() => break,
            _ => return Err(invalid("invalid record field delimiter")),
        }
    }
    if values.len() != fields.len() {
        return Err(invalid("record field count mismatch"));
    }
    let mut result = length(fields.len())?.to_be_bytes().to_vec();
    for (field, value) in fields.iter().zip(values) {
        result.extend_from_slice(&field.oid.to_be_bytes());
        if let Some(value) = value {
            let bytes = if field.oid == 2249 {
                record_binary(
                    &value,
                    field
                        .fields
                        .as_deref()
                        .ok_or_else(|| invalid("missing nested record layout"))?,
                )?
            } else {
                value_binary(&Value::Text(value), field.oid)?
                    .ok_or_else(|| invalid("nonnull record field lost"))?
            };
            result.extend_from_slice(&length(bytes.len())?.to_be_bytes());
            result.extend_from_slice(&bytes);
        } else {
            result.extend_from_slice(&(-1i32).to_be_bytes());
        }
    }
    Ok(result)
}

fn value_binary(value: &Value, oid: u32) -> io::Result<Option<Vec<u8>>> {
    if matches!(value, Value::Null) {
        return Ok(None);
    }
    if let Value::Bytes(bytes) = value {
        if oid == 700 {
            astersql_types::pg_array::float4_binary_input(bytes).map_err(|(_, m)| invalid(m))?;
            return Ok(Some(bytes.clone()));
        }
        if oid == 1021 {
            return astersql_types::pg_array::PgArray::float4_from_binary(bytes)
                .map_err(|e| invalid(&e.to_string()))?
                .to_binary()
                .map(Some)
                .map_err(|e| invalid(&e.to_string()));
        }
        if oid == 701 {
            astersql_types::pg_array::float8_binary_input(bytes).map_err(|(_, m)| invalid(m))?;
            return Ok(Some(bytes.clone()));
        }
        if oid == 1022 {
            return astersql_types::pg_array::PgArray::float8_from_binary(bytes)
                .map_err(|e| invalid(&e.to_string()))?
                .to_binary()
                .map(Some)
                .map_err(|e| invalid(&e.to_string()));
        }
    }
    if oid == 17 {
        return Ok(Some(match value {
            Value::Bytes(bytes) => bytes.clone(),
            Value::Text(s) => s.as_bytes().to_vec(),
            _ => return Err(invalid("invalid bytea value")),
        }));
    }
    if oid == 2206 {
        return match value {
            Value::Text(text) => text
                .parse::<u32>()
                .map(|oid| Some(oid.to_be_bytes().to_vec()))
                .map_err(|_| invalid("invalid regtype OID")),
            _ => Err(invalid("regtype requires its OID carrier")),
        };
    }
    if oid == 24 {
        return match value {
            Value::Signed(oid) => u32::try_from(*oid)
                .map(|oid| Some(oid.to_be_bytes().to_vec()))
                .map_err(|_| invalid("invalid regproc OID")),
            _ => Err(invalid("regproc requires its OID carrier")),
        };
    }
    if oid == 1034 {
        // PG18 aclitem has no typsend; even an explicit empty aclitem[] is rejected.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            astersql_session::runtime::PgFunctionError {
                state: "42883",
                message: "no binary output function available for type aclitem".into(),
                detail: None,
                hint: None,
                position: None,
            },
        ));
    }
    let text = value_text(value, oid)?.unwrap();
    let text = std::str::from_utf8(&text).map_err(|_| invalid("invalid binary value"))?;
    let bad = |_| invalid("invalid binary integer value");
    let bytes = match oid {
        16 => vec![u8::from(text == "t")],
        18 => {
            // PG's empty internal char is a zero byte in binary format.
            if text.is_empty() {
                return Ok(Some(vec![0]));
            }
            if text.len() != 1 {
                return Err(invalid("invalid internal char"));
            }
            text.as_bytes().to_vec()
        }
        21 => text.parse::<i16>().map_err(bad)?.to_be_bytes().to_vec(),
        23 => text.parse::<i32>().map_err(bad)?.to_be_bytes().to_vec(),
        20 => text.parse::<i64>().map_err(bad)?.to_be_bytes().to_vec(),
        26 | 28 | 2205 => text.parse::<u32>().map_err(bad)?.to_be_bytes().to_vec(),
        700 => text
            .parse::<f32>()
            .map_err(|_| invalid("invalid float4"))?
            .to_be_bytes()
            .to_vec(),
        701 => text
            .parse::<f64>()
            .map_err(|_| invalid("invalid float8"))?
            .to_be_bytes()
            .to_vec(),
        // PostgreSQL json_send returns the same validated original text, with
        // no jsonb version byte or MySQL BinaryJSON type code.
        114 | 19 | 25 | 194 | 705 | 1042 | 1043 => text.as_bytes().to_vec(),
        // jsonb_send uses version 1 followed by jsonb_out text, never the
        // engine's internal JSON memory representation.
        3802 => [b"\x01".as_slice(), text.as_bytes()].concat(),
        3904 => text
            .parse::<astersql_types::pg_int4range::PgInt4Range>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .to_binary(),
        3906 => text
            .parse::<astersql_types::pg_numrange::PgNumRange>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .to_binary(),
        1700 => binary_numeric(text)?,
        22 | 30 | 1000 | 1001 | 1005 | 1007 | 1009 | 1014 | 1015 | 1182 | 1183 | 1115 | 1185
        | 1187 | 2951 | 199 | 3807 | 1016 | 1021 | 1022 | 1231 | 1028 | 1003 => {
            binary_array(text, oid)?
        }
        1082 => text
            .parse::<astersql_types::pg_temporal::PgDate>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_binary()
            .to_vec(),
        1083 => text
            .parse::<astersql_types::pg_temporal::PgTime>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_binary()
            .to_vec(),
        2950 => text
            .parse::<astersql_types::pg_uuid::PgUuid>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .as_bytes()
            .to_vec(),
        1186 => text
            .parse::<astersql_types::pg_temporal::PgInterval>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_binary()
            .to_vec(),
        1184 => text
            .parse::<astersql_types::pg_temporal::PgTimestampTz>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_binary()
            .to_vec(),
        1114 => text
            .parse::<astersql_types::pg_temporal::PgTimestamp>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_binary()
            .to_vec(),
        _ => return Err(invalid("unsupported binary result type")),
    };
    Ok(Some(bytes))
}

#[derive(Debug)]
enum ArrayTextValue {
    Array(Vec<ArrayTextValue>),
    Item(Option<String>),
}

fn parse_array_text(
    chars: &[char],
    position: &mut usize,
    dimensions_remaining: usize,
) -> io::Result<ArrayTextValue> {
    if dimensions_remaining == 0 {
        return Err(invalid("too many PostgreSQL array dimensions"));
    }
    if chars.get(*position) != Some(&'{') {
        return Err(invalid("invalid PostgreSQL array text"));
    }
    *position += 1;
    let mut values = Vec::new();
    if chars.get(*position) == Some(&'}') {
        *position += 1;
        return Ok(ArrayTextValue::Array(values));
    }
    loop {
        let value = if chars.get(*position) == Some(&'{') {
            parse_array_text(chars, position, dimensions_remaining - 1)?
        } else {
            let quoted = chars.get(*position) == Some(&'"');
            if quoted {
                *position += 1;
            }
            let mut item = String::new();
            let mut escaped = false;
            let mut closed = !quoted;
            while let Some(character) = chars.get(*position).copied() {
                match character {
                    '\\' => {
                        escaped = true;
                        *position += 1;
                        item.push(
                            *chars
                                .get(*position)
                                .ok_or_else(|| invalid("invalid array escape"))?,
                        );
                        *position += 1;
                    }
                    '"' if quoted => {
                        *position += 1;
                        closed = true;
                        break;
                    }
                    ',' | '}' if !quoted => break,
                    '{' | '}' if quoted => {
                        item.push(character);
                        *position += 1;
                    }
                    _ => {
                        item.push(character);
                        *position += 1;
                    }
                }
            }
            if !closed || (!quoted && item.is_empty()) {
                return Err(invalid("invalid PostgreSQL array item"));
            }
            ArrayTextValue::Item(if !quoted && !escaped && item == "NULL" {
                None
            } else {
                Some(item)
            })
        };
        values.push(value);
        match chars.get(*position) {
            Some(',') => {
                *position += 1;
                if chars.get(*position) == Some(&'}') {
                    return Err(invalid("empty PostgreSQL array item"));
                }
            }
            Some('}') => {
                *position += 1;
                break;
            }
            _ => return Err(invalid("invalid PostgreSQL array delimiter")),
        }
    }
    Ok(ArrayTextValue::Array(values))
}

pub(crate) fn catalog_array_items(text: &str) -> io::Result<Vec<Option<String>>> {
    let chars = text.chars().collect::<Vec<_>>();
    let mut position = 0;
    let ArrayTextValue::Array(items) = parse_array_text(&chars, &mut position, 1)? else {
        unreachable!("array parser returns an array root");
    };
    if position != chars.len() {
        return Err(invalid("trailing PostgreSQL array text"));
    }
    items
        .into_iter()
        .map(|item| match item {
            ArrayTextValue::Item(value) => Ok(value),
            ArrayTextValue::Array(_) => Err(invalid("expected a one-dimensional catalog array")),
        })
        .collect()
}

fn array_shape(value: &ArrayTextValue) -> io::Result<Vec<usize>> {
    let ArrayTextValue::Array(values) = value else {
        return Err(invalid("invalid PostgreSQL array root"));
    };
    if values.is_empty() {
        return Ok(vec![0]);
    }
    let nested = matches!(values.first(), Some(ArrayTextValue::Array(_)));
    if values
        .iter()
        .any(|value| matches!(value, ArrayTextValue::Array(_)) != nested)
    {
        return Err(invalid("inconsistent PostgreSQL array dimensions"));
    }
    let mut shape = vec![values.len()];
    if nested {
        let child = array_shape(&values[0])?;
        for value in &values[1..] {
            if array_shape(value)? != child {
                return Err(invalid("inconsistent PostgreSQL array dimensions"));
            }
        }
        shape.extend(child);
    }
    Ok(shape)
}

fn flatten_array(value: &ArrayTextValue, output: &mut Vec<Option<String>>) {
    if let ArrayTextValue::Array(values) = value {
        for value in values {
            match value {
                ArrayTextValue::Array(_) => flatten_array(value, output),
                ArrayTextValue::Item(item) => output.push(item.clone()),
            }
        }
    }
}

/// Encode PostgreSQL's base-10000 binary numeric representation.
fn binary_numeric(text: &str) -> io::Result<Vec<u8>> {
    text.parse::<astersql_types::pg_numeric::PgNumeric>()
        .map(|value| value.to_binary())
        .map_err(|e| invalid(&e.to_string()))
}

// Ordinary array results and Bind share the canonical element codecs.
fn typed_array_result(
    bytes: &[u8],
    oid: u32,
) -> Result<astersql_types::pg_array::PgArray, (&'static str, String)> {
    crate::pg_extended::array_text(bytes, oid)
}

/// Catalog and expression arrays use the same recursive PostgreSQL binary layout.
fn binary_array(text: &str, oid: u32) -> io::Result<Vec<u8>> {
    if matches!(
        oid,
        1000 | 1001
            | 1005
            | 1007
            | 1009
            | 1014
            | 1015
            | 1182
            | 1183
            | 1115
            | 1185
            | 1187
            | 2951
            | 199
            | 3807
            | 1016
            | 1021
            | 1022
            | 1231
    ) {
        return typed_array_result(text.as_bytes(), oid)
            .map_err(|(_, message)| invalid(&message))?
            .to_binary()
            .map_err(|error| invalid(&error.to_string()));
    }
    let vector = matches!(oid, 22 | 30);
    let element_oid: u32 = match oid {
        22 | 1005 => 21,
        30 | 1028 => 26,
        1007 => 23,
        1182 => 1082,
        1183 => 1083,
        1115 => 1114,
        1185 => 1184,
        1187 => 1186,
        2951 => 2950,
        199 => 114,
        3807 => 3802,
        1016 => 20,
        1009 => 25,
        1003 => 19,
        1015 => 1043,
        1014 => 1042,
        1000 => 16,
        1021 => 700,
        1022 => 701,
        1231 => 1700,
        _ => unreachable!(),
    };
    let (values, dimensions, lower_bounds) = if vector {
        let values = text
            .split_ascii_whitespace()
            .map(|s| Some(s.to_owned()))
            .collect::<Vec<_>>();
        let dims =
            vec![i32::try_from(values.len()).map_err(|_| invalid("array dimension too large"))?];
        (values, dims, vec![0i32])
    } else {
        let chars = text.chars().collect::<Vec<_>>();
        let mut position = 0;
        let parsed = parse_array_text(&chars, &mut position, 6)?;
        if position != chars.len() {
            return Err(invalid("trailing PostgreSQL array text"));
        }
        let shape = if matches!(&parsed,ArrayTextValue::Array(values) if values.is_empty()) {
            vec![]
        } else {
            array_shape(&parsed)?
        };
        let mut values = Vec::new();
        flatten_array(&parsed, &mut values);
        let dimensions = shape
            .iter()
            .map(|value| i32::try_from(*value).map_err(|_| invalid("array dimension too large")))
            .collect::<io::Result<Vec<_>>>()?;
        (values, dimensions, vec![1i32; shape.len()])
    };
    let dimension_count = if vector || !values.is_empty() {
        dimensions.len()
    } else {
        0
    };
    let mut output = i32::try_from(dimension_count)
        .map_err(|_| invalid("array rank too large"))?
        .to_be_bytes()
        .to_vec();
    output.extend_from_slice(&i32::from(values.iter().any(Option::is_none)).to_be_bytes());
    output.extend_from_slice(&element_oid.to_be_bytes());
    for (dimension, lower_bound) in dimensions.into_iter().zip(lower_bounds) {
        output.extend_from_slice(&dimension.to_be_bytes());
        output.extend_from_slice(&lower_bound.to_be_bytes());
    }
    for value in values {
        let bytes = match value {
            Some(text) => value_binary(&Value::Text(text), element_oid)?.unwrap(),
            None => {
                output.extend_from_slice(&(-1i32).to_be_bytes());
                continue;
            }
        };
        output.extend_from_slice(&length(bytes.len())?.to_be_bytes());
        output.extend_from_slice(&bytes);
    }
    Ok(output)
}
/// Legacy bytea text encoding for the session bytea_output workflow.
/// Printable ASCII is literal; backslash doubles and other bytes use octal.
#[allow(dead_code)] // Session setting integration belongs to its own workflow.
pub(crate) fn bytea_escape(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    for &byte in bytes {
        match byte {
            b'\\' => result.extend_from_slice(b"\\\\"),
            0x20..=0x7e => result.push(byte),
            _ => result.extend_from_slice(&[
                b'\\',
                b'0' + (byte >> 6),
                b'0' + ((byte >> 3) & 7),
                b'0' + (byte & 7),
            ]),
        }
    }
    result
}

fn bytea(bytes: &[u8]) -> Vec<u8> {
    astersql_types::pg_array::bytea_text_output(bytes).into_bytes()
}

/// Encode a complete result before writing any metadata so unsupported values
/// cannot leave the client in a partially described result stream.
pub(crate) fn encode(result: &QueryResult, command: &str) -> io::Result<Vec<(u8, Vec<u8>)>> {
    encode_formats(result, command, &[])
}

/// Formats are local to a bound portal; simple Query and statement Describe use text.
pub(crate) fn encode_formats(
    result: &QueryResult,
    command: &str,
    formats: &[usize],
) -> io::Result<Vec<(u8, Vec<u8>)>> {
    encode_formats_interval(result, command, formats, Default::default())
}

pub(crate) fn encode_formats_interval(
    result: &QueryResult,
    command: &str,
    formats: &[usize],
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
) -> io::Result<Vec<(u8, Vec<u8>)>> {
    if !formats.is_empty()
        && (formats.len() != result.columns.len() || formats.iter().any(|f| *f > 1))
    {
        return Err(invalid("invalid result formats"));
    }
    if !result.column_origins.is_empty() && result.column_origins.len() != result.columns.len() {
        return Err(invalid("engine column origin count mismatch"));
    }
    if !result.catalog_column_origins.is_empty()
        && result.catalog_column_origins.len() != result.columns.len()
    {
        return Err(invalid("catalog column origin count mismatch"));
    }
    let mut messages = Vec::new();
    if !result.columns.is_empty() {
        let mut body = count(result.columns.len())?.to_be_bytes().to_vec();
        if result.native_types.len() != result.columns.len() {
            return Err(invalid("engine type metadata count mismatch"));
        }
        let types = result
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let native = result.native_types.get(i);
                if matches!(command, "INSERT" | "UPDATE" | "DELETE")
                    && c.charset != 63
                    && native.is_some_and(|tp| tp.code == 15)
                {
                    Ok((1043, -1))
                } else {
                    pg_type(c, native)
                }
            })
            .collect::<io::Result<Vec<_>>>()?;
        for (index, (column, (oid, size))) in result.columns.iter().zip(&types).enumerate() {
            if column.name.contains('\0') {
                return Err(invalid("result name contains NUL"));
            }
            body.extend_from_slice(column.name.as_bytes());
            body.push(0);
            let catalog_origin = result.catalog_column_origins.get(index).copied().flatten();
            let native_origin = result.column_origins.get(index).copied().flatten();
            if catalog_origin.is_some() && native_origin.is_some() {
                return Err(invalid("conflicting native and catalog column origins"));
            }
            let (table_oid, attribute) = if let Some((origin_oid, attribute)) = catalog_origin {
                // xmin is a system attribute; only its xid type proves that origin.
                if (attribute <= 0 && !(attribute == -2 && *oid == 28))
                    || !crate::pg_oid::SYSTEM_RELATIONS
                        .iter()
                        .any(|(_, registered)| *registered == origin_oid)
                {
                    return Err(invalid("unregistered catalog column origin"));
                }
                (origin_oid, attribute)
            } else {
                match native_origin {
                    Some(origin) if origin.attribute_number > 0 => (
                        crate::pg_oid::table_oid(origin.table_id)
                            .map_err(|error| invalid(&error.to_string()))?,
                        origin.attribute_number,
                    ),
                    Some(_) => return Err(invalid("invalid physical column attribute number")),
                    None => (0, 0), // Unknown or non-physical expression; never infer from a label.
                }
            };
            body.extend_from_slice(&table_oid.to_be_bytes());
            body.extend_from_slice(&attribute.to_be_bytes());
            body.extend_from_slice(&oid.to_be_bytes());
            body.extend_from_slice(&size.to_be_bytes());
            let typmod = if matches!(*oid, 1042 | 1043 | 1014 | 1015) {
                result
                    .native_types
                    .get(index)
                    .filter(|tp| tp.length >= 0)
                    .and_then(|tp| i32::try_from(tp.length).ok())
                    .and_then(|length| length.checked_add(4))
                    .unwrap_or(-1)
            } else if matches!(*oid, 1083 | 1183 | 1115 | 1185 | 1114 | 1184) {
                result
                    .native_types
                    .get(index)
                    .map(|tp| tp.decimal as i32)
                    .filter(|precision| (0..=6).contains(precision))
                    .unwrap_or(-1)
            } else if matches!(*oid, 1186 | 1187) {
                result
                    .native_types
                    .get(index)
                    .filter(|tp| tp.length >= 0 || tp.decimal >= 0)
                    .map(|tp| {
                        ((if tp.length < 0 {
                            0x7fff
                        } else {
                            tp.length as i32
                        }) << 16)
                            | if tp.decimal < 0 {
                                0xffff
                            } else {
                                tp.decimal as i32
                            }
                    })
                    .unwrap_or(-1)
            } else if matches!(*oid, 1700 | 1231) {
                result
                    .native_types
                    .get(index)
                    .filter(|tp| {
                        (matches!(tp.code, 0 | 246)
                            || tp.postgresql_array_element
                                == Some(astersql_session::runtime::PostgreSQLArrayElement::Numeric))
                            && (1..=1000).contains(&tp.length)
                            && (-1000..=1000).contains(&tp.decimal)
                    })
                    .map(|tp| (((tp.length as i32) << 16) | ((tp.decimal as i32) & 0x7ff)) + 4)
                    .unwrap_or(-1)
            } else {
                -1
            };
            body.extend_from_slice(&typmod.to_be_bytes());
            body.extend_from_slice(
                &(formats.get(index).copied().unwrap_or(0) as i16).to_be_bytes(),
            );
        }
        messages.push((b'T', body));
        for row in &result.rows {
            if row.len() != result.columns.len() {
                return Err(invalid("result column count mismatch"));
            }
            let mut body = count(row.len())?.to_be_bytes().to_vec();
            for (index, (value, (oid, _))) in row.iter().zip(&types).enumerate() {
                // This adapter is the explicit native-result bridge. Validate a
                // typed MySQL duration before the PG codec parses day-time text:
                // a legal negative/long TIME is an unsupported conversion, not
                // malformed PG input. Both result formats share this boundary.
                if result.native_types[index].code == 11 {
                    if let Value::Text(text) = value {
                        let native = &result.native_types[index];
                        if let Ok((duration, false)) = astersql_types::time::ParseDuration(
                            &astersql_types::time::StrictContext,
                            text,
                            // Unspecified PG precision still retains all six
                            // fractional digits at this shared transport boundary.
                            if native.decimal == -1 {
                                6
                            } else {
                                native.decimal as i32
                            },
                        ) {
                            astersql_types::pg_temporal::PgTime::from_mysql_duration(duration)
                                .map_err(|error| {
                                    io::Error::new(io::ErrorKind::InvalidData, error)
                                })?;
                        }
                    }
                }
                let binary = formats.get(index) == Some(&1);
                let text = if binary {
                    if *oid == 2249 {
                        match value_text(value, *oid)? {
                            None => None,
                            Some(text) => Some(record_binary(
                                std::str::from_utf8(&text)
                                    .map_err(|_| invalid("invalid record UTF8"))?,
                                result
                                    .native_types
                                    .get(index)
                                    .and_then(|tp| tp.postgresql_record_fields.as_deref())
                                    .ok_or_else(|| invalid("missing record field layout"))?,
                            )?),
                        }
                    } else {
                        value_binary(value, *oid)?
                    }
                } else if *oid == 1187 {
                    value_text(value, *oid)?
                        .map(|text| {
                            use astersql_types::pg_array::{PgArray, PgArrayElement};
                            let array = PgArray::from_text_with(&text, 25, -1, b',', |text, _| {
                                text.parse::<astersql_types::pg_temporal::PgInterval>()
                                    .map(|v| {
                                        PgArrayElement::Text(v.format_with_style(interval_style))
                                    })
                            })
                            .map_err(|_| invalid("invalid interval array result"))?;
                            array
                                .to_text(b',')
                                .map(String::into_bytes)
                                .map_err(|e| invalid(&e.to_string()))
                        })
                        .transpose()?
                } else if *oid == 1186 {
                    value_text(value, *oid)?
                        .map(|text| {
                            let text = std::str::from_utf8(&text)
                                .map_err(|_| invalid("invalid interval UTF8"))?;
                            let v = text
                                .parse::<astersql_types::pg_temporal::PgInterval>()
                                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            Ok::<_, io::Error>(v.format_with_style(interval_style).into_bytes())
                        })
                        .transpose()?
                } else {
                    value_text(value, *oid)?
                };
                if result.native_types[index].code == 7 && text.is_some() {
                    // Native TIMESTAMP displays cannot prove which storage and
                    // session timezone conversions have run. Calendar validation
                    // above still reports invalid/zero dates as 22008, but a
                    // valid display needs explicit provenance before bridging.
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        astersql_types::pg_temporal::PgTemporalError::TimestampBridge,
                    ));
                }
                if let Some(text) = text {
                    if !binary && text.contains(&0) {
                        return Err(invalid("PostgreSQL text cannot contain NUL"));
                    }
                    body.extend_from_slice(&length(text.len())?.to_be_bytes());
                    body.extend_from_slice(&text);
                } else {
                    body.extend_from_slice(&(-1i32).to_be_bytes());
                }
            }
            messages.push((b'D', body));
        }
    }
    let completion = match command {
        "SELECT" => format!("SELECT {}", result.rows.len()),
        "INSERT" => format!("INSERT 0 {}", result.state.affected_rows),
        "UPDATE" | "DELETE" => format!("{command} {}", result.state.affected_rows),
        _ => command.into(),
    };
    messages.push((b'C', [completion.as_bytes(), b"\0"].concat()));
    Ok(messages)
}
pub(crate) fn write_result(
    socket: &mut impl io::Write,
    result: &QueryResult,
    command: &str,
    style: astersql_types::pg_temporal::PgIntervalStyle,
) -> io::Result<()> {
    for (tag, body) in encode_formats_interval(result, command, &[], style)? {
        write_message(socket, tag, &body)?;
    }
    Ok(())
}

/// Preserve calendar diagnostics carried by the I/O encoder without changing
/// unrelated unsupported-codec errors.
pub(crate) fn encoding_sqlstate(error: &io::Error) -> &'static str {
    if let Some(function) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<astersql_session::runtime::PgFunctionError>())
    {
        return function.state;
    }
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<astersql_types::pg_temporal::PgTemporalError>())
        .map_or("0A000", |error| error.sqlstate())
}

/// Fetch the worker setting only for interval results; other SQL traffic does
/// not need an additional worker round trip.
pub(crate) fn interval_style(
    result: &QueryResult,
    context: &dyn crate::conn::TiDBContext,
) -> crate::conn::ConnResult<astersql_types::pg_temporal::PgIntervalStyle> {
    if result.native_types.iter().any(|tp| {
        tp.code == astersql_parser_mysql::r#type::TypePgInterval
            || tp.postgresql_array_element
                == Some(astersql_session::runtime::PostgreSQLArrayElement::Interval)
    }) {
        context.pg_interval_style(None)
    } else {
        Ok(Default::default())
    }
}
