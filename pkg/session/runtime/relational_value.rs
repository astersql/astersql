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

use super::*;
thread_local! {
    static BUILD_DIVISION_PRECISION: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}
/// Carry the definition's decimal context through the synchronous relational
/// executor. Each pooled session runs on its own thread; Drop restores nested
/// contexts even when SQL evaluation exits with an error.
pub(super) struct BuildDivisionPrecision(Option<i32>);
impl BuildDivisionPrecision {
    pub(super) fn enter(precision: i32) -> SessionResult<Self> {
        if !(0..=30).contains(&precision) {
            return Err(SessionError::new("invalid definition division precision"));
        }
        Ok(Self(
            BUILD_DIVISION_PRECISION.with(|slot| slot.replace(Some(precision))),
        ))
    }
}
impl Drop for BuildDivisionPrecision {
    fn drop(&mut self) {
        BUILD_DIVISION_PRECISION.with(|slot| slot.set(self.0));
    }
}

#[cfg(test)]
#[path = "relational_value_test.rs"]
mod tests;

/// MySQL three-valued truth conversion used by relational predicates.
pub(super) fn relational_truth(value: Option<&str>) -> Option<bool> {
    value.map(|value| {
        if value.eq_ignore_ascii_case("true") {
            return true;
        }
        if value.eq_ignore_ascii_case("false") {
            return false;
        }
        if value.trim_start().starts_with('[') {
            if let Ok(vector) = astersql_types::vector::ParseVectorFloat32(value) {
                return vector.Len() != 0;
            }
        }
        value.parse::<f64>().unwrap_or(0.0) != 0.0
    })
}

pub(super) fn relational_row_items(expression: &ast::ExprNode) -> Option<&[ast::ExprNode]> {
    match &expression.Kind {
        ast::ExprKind::Row(items) => Some(items),
        ast::ExprKind::Parentheses(inner) | ast::ExprKind::Collate { Expr: inner, .. } => {
            relational_row_items(inner)
        }
        _ => None,
    }
}

pub(crate) fn relational_compare(left: &str, right: &str) -> std::cmp::Ordering {
    // Vector parsing builds an error stack for ordinary scalar text.  Only a
    // bracketed literal can be a vector, so avoid that costly failed parse for
    // every scalar predicate comparison.
    if left.trim_start().starts_with('[') && right.trim_start().starts_with('[') {
        if let (Ok(left), Ok(right)) = (
            astersql_types::vector::ParseVectorFloat32(left),
            astersql_types::vector::ParseVectorFloat32(right),
        ) {
            return left.Compare(&right).cmp(&0);
        }
    }
    match (
        relational_integer_value(left),
        relational_integer_value(right),
    ) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => match (left.parse::<f64>(), right.parse::<f64>()) {
            (Ok(left), Ok(right)) => left
                .partial_cmp(&right)
                .unwrap_or(std::cmp::Ordering::Equal),
            (Ok(left), Err(_)) => left
                .partial_cmp(&relational_numeric_prefix(right).unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal),
            (Err(_), Ok(right)) => relational_numeric_prefix(left)
                .unwrap_or(0.0)
                .partial_cmp(&right)
                .unwrap_or(std::cmp::Ordering::Equal),
            _ => left.cmp(right),
        },
    }
}

/// MySQL compares a string operand with a numeric operand in the numeric
/// context selected by the expression types. For non-decimal mixed operands,
/// TiDB uses DOUBLE, so integers beyond 2^53 intentionally lose precision.
pub(super) fn relational_expression_compare(
    left_expression: &ast::ExprNode,
    right_expression: &ast::ExprNode,
    left: &str,
    right: &str,
    row: &HashMap<String, Option<String>>,
) -> std::cmp::Ordering {
    relational_typed_compare(
        left,
        right,
        relational_expression_is_string(left_expression, row),
        relational_expression_is_string(right_expression, row),
    )
}

pub(super) fn relational_typed_compare(
    left: &str,
    right: &str,
    left_is_string: bool,
    right_is_string: bool,
) -> std::cmp::Ordering {
    // A VECTOR compared with its textual literal uses VECTOR semantics after
    // implicit conversion, rather than the generic string/numeric coercion.
    // This also preserves TiDB's dimension-first ordering.
    if left.trim_start().starts_with('[')
        && right.trim_start().starts_with('[')
        && let (Ok(left), Ok(right)) = (
            astersql_types::vector::ParseVectorFloat32(left),
            astersql_types::vector::ParseVectorFloat32(right),
        )
    {
        return left.Compare(&right).cmp(&0);
    }
    if left_is_string != right_is_string {
        return relational_numeric_prefix(left)
            .unwrap_or(0.0)
            .partial_cmp(&relational_numeric_prefix(right).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal);
    }
    relational_compare(left, right)
}

fn relational_expression_column<'a>(
    expression: &ast::ExprNode,
    table: &'a astersql_meta_model::TableInfo,
) -> Option<&'a astersql_meta_model::ColumnInfo> {
    let ast::ExprKind::Column(name) = &expression.Kind else {
        return None;
    };
    let qualified = (!name.Table.L.is_empty()).then(|| format!("{}.{}", name.Table.L, name.Name.L));
    table
        .Columns
        .iter()
        .find(|column| {
            qualified
                .as_ref()
                .is_some_and(|qualified| column.Name.L == *qualified)
        })
        .or_else(|| {
            table
                .Columns
                .iter()
                .find(|column| column.Name.L == name.Name.L)
        })
}

fn relational_collated_string_column(column: &astersql_meta_model::ColumnInfo) -> bool {
    astersql_types::field::IsString(column.GetType())
        || matches!(
            column.GetType(),
            astersql_parser_mysql::r#type::TypeEnum | astersql_parser_mysql::r#type::TypeSet
        )
}

/// Adapt the preserved predicate AST to the shared formal text factory. The
/// caller supplies the existing session/table recursion, including bound ESCAPE.
pub(super) fn pg_pattern_value(
    expression: &ast::ExprNode,
    mut evaluate: impl FnMut(&ast::ExprNode) -> SessionResult<Option<String>>,
) -> SessionResult<Option<String>> {
    use astersql_expression::BuildContext;
    let ast::ExprKind::Like {
        Expr,
        Pattern,
        Escape,
        EscapeExpr,
        Not,
        IsLike,
        ..
    } = &expression.Kind
    else {
        unreachable!()
    };
    let left = pg_conditional_collation(Expr)?;
    let right = pg_conditional_collation(Pattern)?;
    if left
        .as_ref()
        .zip(right.as_ref())
        .is_some_and(|(l, r)| l != r)
    {
        let error = super::function_diagnostics::PgFunctionError {
            detail: None,
            state: "42P21",
            message: "collation mismatch between explicit collations".into(),
            hint: None,
            position: None,
        };
        return Err(SessionError::with_source(
            error.to_string(),
            astersql_errors::SharedError::new(error),
        ));
    }
    let collation = left.or(right).unwrap_or_else(|| "C".into());
    let values = [
        evaluate(Expr)?,
        evaluate(Pattern)?,
        match EscapeExpr {
            Some(expr) => evaluate(expr)?,
            None => Some(Escape.clone()),
        },
    ];
    let args = values
        .into_iter()
        .map(|value| {
            let mut arg = value.as_deref().map_or_else(
                astersql_expression::NewNull,
                astersql_expression::NewStrConst,
            );
            let mut tp =
                astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeVarString);
            tp.SetCollate(collation.clone());
            arg.RetType = Some(tp);
            Box::new(arg) as Box<dyn astersql_expression::Expression>
        })
        .collect();
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::new(
            astersql_expression_exprstatic::NewEvalContext(vec![
                astersql_expression_exprstatic::WithSQLDialect(ast::SqlDialect::PostgreSQL),
            ]),
        )),
    ]);
    let function = astersql_expression::NewFunctionBase(
        &context,
        if *IsLike { "like" } else { "ilike" },
        *astersql_expression::types::NewFieldType(astersql_parser_mysql::r#type::TypeTiny),
        args,
    )
    .map_err(|e| session_error("build PG pattern", e))?;
    let (value, null) = function
        .EvalInt(
            context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|e| {
            let shared = e.into_shared();
            if let Some(e) =
                shared.downcast_ref::<astersql_expression::formal_registry::PgPatternError>()
            {
                let error = super::function_diagnostics::PgFunctionError {
                    detail: None,
                    state: e.state,
                    message: e.message.into(),
                    hint: e.hint,
                    position: None,
                };
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            } else {
                SessionError::with_source("evaluate PG pattern", shared)
            }
        })?;
    Ok(relational_boolean_value(
        (!null).then_some((value != 0) != *Not),
    ))
}

/// Evaluate predicates with the table column's collation.  The generic row
/// evaluator has no schema argument and therefore deliberately falls back to
/// binary comparison; table scans must retain MySQL's non-binary string
/// semantics for comparisons, IN and LIKE.
pub(super) fn relational_table_expression_value(
    expression: &ast::ExprNode,
    row: &HashMap<String, Option<String>>,
    table: &astersql_meta_model::TableInfo,
) -> SessionResult<Option<String>> {
    if matches!(expression.Kind, ast::ExprKind::Like { .. })
        && PG_CAST_TABLE.with(|slot| slot.borrow().is_some())
    {
        return pg_pattern_value(expression, |expr| {
            relational_table_expression_value(expr, row, table)
        });
    }
    if let Some(value) = pg_numeric_literal_value(expression) {
        return value.map(Some);
    }
    match &expression.Kind {
        ast::ExprKind::Parentheses(inner) => relational_table_expression_value(inner, row, table),
        ast::ExprKind::Binary { Op, L, R } if Op.eq_ignore_ascii_case("and") => {
            let left =
                relational_truth(relational_table_expression_value(L, row, table)?.as_deref());
            let right =
                relational_truth(relational_table_expression_value(R, row, table)?.as_deref());
            Ok(relational_boolean_value(match (left, right) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }))
        }
        ast::ExprKind::Binary { Op, L, R } if Op.eq_ignore_ascii_case("or") => {
            let left =
                relational_truth(relational_table_expression_value(L, row, table)?.as_deref());
            let right =
                relational_truth(relational_table_expression_value(R, row, table)?.as_deref());
            Ok(relational_boolean_value(match (left, right) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            }))
        }
        ast::ExprKind::Binary { Op, L, R }
            if matches!(
                Op.as_str(),
                "=" | "==" | "!=" | "<>" | ">" | ">=" | "<" | "<="
            ) =>
        {
            let left_column = relational_expression_column(L, table);
            let right_column = relational_expression_column(R, table);
            let Some(column) = left_column.or(right_column) else {
                return relational_expression_value(expression, row);
            };
            let left_is_string = left_column.is_some_and(relational_collated_string_column)
                || left_column.is_none() && relational_expression_is_string(L, row);
            let right_is_string = right_column.is_some_and(relational_collated_string_column)
                || right_column.is_none() && relational_expression_is_string(R, row);
            let has_temporal_column = left_column.into_iter().chain(right_column).any(|column| {
                matches!(
                    column.GetType(),
                    astersql_parser_mysql::r#type::TypeDate
                        | astersql_parser_mysql::r#type::TypeDatetime
                        | astersql_parser_mysql::r#type::TypeTimestamp
                )
            });
            let temporal_mixed_with_numeric = left_column.is_some_and(|column| {
                matches!(
                    column.GetType(),
                    astersql_parser_mysql::r#type::TypeDate
                        | astersql_parser_mysql::r#type::TypeDatetime
                        | astersql_parser_mysql::r#type::TypeTimestamp
                )
            }) && right_column.is_none()
                && !right_is_string
                || right_column.is_some_and(|column| {
                    matches!(
                        column.GetType(),
                        astersql_parser_mysql::r#type::TypeDate
                            | astersql_parser_mysql::r#type::TypeDatetime
                            | astersql_parser_mysql::r#type::TypeTimestamp
                    )
                }) && left_column.is_none()
                    && !left_is_string;
            if left_is_string != right_is_string && !has_temporal_column
                || temporal_mixed_with_numeric
            {
                let left = relational_table_expression_value(L, row, table)?;
                let right = relational_table_expression_value(R, row, table)?;
                let compared = left.as_deref().zip(right.as_deref()).map(|(left, right)| {
                    let ordering = relational_expression_compare(L, R, left, right, row);
                    match Op.as_str() {
                        "=" | "==" => ordering.is_eq(),
                        "!=" | "<>" => !ordering.is_eq(),
                        ">" => ordering.is_gt(),
                        ">=" => ordering.is_ge(),
                        "<" => ordering.is_lt(),
                        "<=" => ordering.is_le(),
                        _ => unreachable!("comparison operator checked above"),
                    }
                });
                return Ok(relational_boolean_value(compared));
            }
            let string_column = relational_collated_string_column(column);
            let temporal_column = matches!(
                column.GetType(),
                astersql_parser_mysql::r#type::TypeDate
                    | astersql_parser_mysql::r#type::TypeDatetime
                    | astersql_parser_mysql::r#type::TypeTimestamp
            );
            if !string_column && !temporal_column {
                return relational_expression_value(expression, row);
            }
            let left = relational_expression_value(L, row)?;
            let right = relational_expression_value(R, row)?;
            let compared = left
                .as_deref()
                .zip(right.as_deref())
                .map(|(left, right)| -> SessionResult<bool> {
                    let left = if is_binary_string_column(column) {
                        display_runtime_value(left.to_owned())
                    } else {
                        left.to_owned()
                    };
                    let right = if is_binary_string_column(column) {
                        display_runtime_value(right.to_owned())
                    } else {
                        right.to_owned()
                    };
                    let ordering = if string_column {
                        astersql_util_collate::GetCollator(column.GetCollate())
                            .Compare(&left, &right)
                            .cmp(&0)
                    } else {
                        let converted_left = runtime_value_to_datum(
                            Some(&left),
                            column,
                            astersql_types::DefaultStmtFlags,
                        )
                        .and_then(|value| {
                            value.ToString().map_err(|error| {
                                session_error("format temporal left operand", error)
                            })
                        });
                        let converted_right = runtime_value_to_datum(
                            Some(&right),
                            column,
                            astersql_types::DefaultStmtFlags,
                        )
                        .and_then(|value| {
                            value.ToString().map_err(|error| {
                                session_error("format temporal right operand", error)
                            })
                        });
                        match (converted_left, converted_right) {
                            (Ok(left), Ok(right)) => relational_compare(&left, &right),
                            _ => relational_expression_compare(L, R, &left, &right, row),
                        }
                    };
                    match Op.as_str() {
                        "=" | "==" => Ok(ordering.is_eq()),
                        "!=" | "<>" => Ok(!ordering.is_eq()),
                        ">" => Ok(ordering.is_gt()),
                        ">=" => Ok(ordering.is_ge()),
                        "<" => Ok(ordering.is_lt()),
                        "<=" => Ok(ordering.is_le()),
                        _ => unreachable!("comparison operator checked above"),
                    }
                })
                .transpose()?;
            Ok(relational_boolean_value(compared))
        }
        ast::ExprKind::InList {
            Expr, List, Not, ..
        } if relational_expression_column(Expr, table)
            .is_some_and(relational_collated_string_column) =>
        {
            let column = relational_expression_column(Expr, table).expect("string column checked");
            let Some(value) = relational_expression_value(Expr, row)? else {
                return Ok(None);
            };
            let collator = astersql_util_collate::GetCollator(column.GetCollate());
            let mut saw_null = false;
            for candidate in List {
                let Some(candidate) = relational_expression_value(candidate, row)? else {
                    saw_null = true;
                    continue;
                };
                if collator.Compare(&value, &candidate) == 0 {
                    return Ok(relational_boolean_value(Some(!*Not)));
                }
            }
            Ok(if saw_null {
                None
            } else {
                relational_boolean_value(Some(*Not))
            })
        }
        ast::ExprKind::Like {
            Expr,
            Pattern,
            Not,
            Escape,
            ..
        } if relational_expression_column(Expr, table)
            .is_some_and(relational_collated_string_column) =>
        {
            let column = relational_expression_column(Expr, table).expect("string column checked");
            let value = relational_expression_value(Expr, row)?;
            let pattern = relational_expression_value(Pattern, row)?;
            let Some((value, pattern)) = value.as_deref().zip(pattern.as_deref()) else {
                return Ok(None);
            };
            let mut wildcard = astersql_util_collate::GetCollator(column.GetCollate()).Pattern();
            wildcard.Compile(pattern, Escape.as_bytes().first().copied().unwrap_or(b'\\'));
            let matched = wildcard.DoMatch(value);
            Ok(relational_boolean_value(Some(if *Not {
                !matched
            } else {
                matched
            })))
        }
        _ => relational_expression_value(expression, row),
    }
}

/// Parse the numeric spellings retained by the relational row codec.
///
/// In particular, `BIT` values are represented as `0x…` so their bytes can
/// round-trip losslessly. MySQL comparisons still treat that representation as
/// an unsigned integer, including `BIT(64)` values above `i64::MAX`.
pub(super) fn relational_integer_value(value: &str) -> Option<i128> {
    let value = value.trim();
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return u128::from_str_radix(hex, 16)
            .ok()
            .and_then(|value| i128::try_from(value).ok());
    }
    // BIT columns are decoded as their raw big-endian bytes (for example
    // BIT(3) value 6 is "\x06"), matching the MySQL protocol result.  Treat
    // that representation numerically when it participates in predicates.
    if !value.is_empty()
        && value.chars().any(char::is_control)
        && value.chars().all(|character| u32::from(character) <= 0xff)
    {
        return value.chars().try_fold(0_i128, |result, character| {
            result
                .checked_mul(256)?
                .checked_add(i128::from(u32::from(character)))
        });
    }
    value.parse::<i128>().ok()
}

pub(super) fn relational_numeric_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start();
    let mut end = 0;
    let mut saw_digit = false;
    let mut saw_dot = false;
    for (index, character) in value.char_indices() {
        let accepted = if index == 0 && matches!(character, '+' | '-') {
            true
        } else if character.is_ascii_digit() {
            saw_digit = true;
            true
        } else if character == '.' && !saw_dot {
            saw_dot = true;
            true
        } else {
            false
        };
        if !accepted {
            break;
        }
        end = index + character.len_utf8();
    }
    saw_digit
        .then(|| value[..end].parse::<f64>().ok())
        .flatten()
}

pub(super) fn parse_runtime_datetime(value: &str) -> Option<chrono::NaiveDateTime> {
    let value = value.trim_matches(['\'', '"']);
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d",
        "%Y%m%d%H%M%S%.f",
        "%Y%m%d",
    ] {
        if let Ok(datetime) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return Some(datetime);
        }
        if let Ok(date) = chrono::NaiveDate::parse_from_str(value, format) {
            return date.and_hms_opt(0, 0, 0);
        }
    }
    None
}

pub(super) fn runtime_time_components(value: &str) -> Option<(i64, i64, i64, u32)> {
    let value = value.trim_matches(['\'', '"']);
    let time = value.rsplit_once(' ').map_or(value, |(_, time)| time);
    let negative = time.starts_with('-');
    let time = time.trim_start_matches(['+', '-']);
    let mut parts = time.split(':');
    let hours = parts.next()?.parse::<i64>().ok()?;
    let minutes = parts.next()?.parse::<i64>().ok()?;
    let seconds = parts.next()?;
    let (seconds, micros) = seconds.split_once('.').map_or((seconds, ""), |parts| parts);
    let seconds = seconds.parse::<i64>().ok()?;
    if minutes > 59 || seconds > 59 {
        return None;
    }
    let micros = format!("{micros:0<6}")
        .chars()
        .take(6)
        .collect::<String>()
        .parse::<u32>()
        .unwrap_or_default();
    Some((
        if negative { -hours } else { hours },
        minutes,
        seconds,
        micros,
    ))
}

pub(super) fn format_mysql_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(format_mysql_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        serde_json::Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    serde_json::to_string(key).expect("serialize JSON object key"),
                    format_mysql_json(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        value => serde_json::to_string(value).expect("serialize JSON scalar"),
    }
}

pub(super) fn relational_boolean_value(value: Option<bool>) -> Option<String> {
    value.map(|value| if value { "1" } else { "0" }.to_owned())
}

pub(super) fn relational_like(pattern: &str, value: &str) -> bool {
    relational_like_with_escape(pattern, value, '\\')
}

fn relational_like_with_escape(pattern: &str, value: &str, escape: char) -> bool {
    enum Token {
        AnySequence,
        AnyCharacter,
        Literal(char),
    }

    // TiDB's wildcard matcher consumes one character for `_`, not one UTF-8
    // byte. Keep the lightweight case-insensitive fallback, but run its state
    // machine over Unicode scalar values so multibyte text has SQL LIKE
    // semantics too.
    let pattern = pattern.to_lowercase();
    let mut pattern = pattern.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(character) = pattern.next() {
        if character == escape {
            tokens.push(Token::Literal(pattern.next().unwrap_or(character)));
        } else {
            tokens.push(match character {
                '%' => Token::AnySequence,
                '_' => Token::AnyCharacter,
                literal => Token::Literal(literal),
            });
        }
    }
    let value = value.to_lowercase().chars().collect::<Vec<_>>();
    let mut current = vec![false; value.len() + 1];
    current[0] = true;
    for token in tokens {
        let mut next = vec![false; value.len() + 1];
        match token {
            Token::AnySequence => {
                next[0] = current[0];
                for index in 1..=value.len() {
                    next[index] = current[index] || next[index - 1];
                }
            }
            Token::AnyCharacter => {
                for index in 1..=value.len() {
                    next[index] = current[index - 1];
                }
            }
            Token::Literal(literal) => {
                for index in 1..=value.len() {
                    next[index] = current[index - 1] && value[index - 1] == literal;
                }
            }
        }
        current = next;
    }
    current[value.len()]
}

pub(super) fn relational_numeric_value(
    expression: &ast::ExprNode,
    row: &HashMap<String, Option<String>>,
) -> SessionResult<Option<i128>> {
    relational_expression_value(expression, row)?
        .map(|value| match value.parse::<i128>() {
            Ok(value) => Ok(value),
            Err(_) if !value.chars().any(|character| character.is_ascii_digit()) => Ok(0),
            Err(error) => Err(session_error("parse relational numeric expression", error)),
        })
        .transpose()
}

pub(super) fn relational_float_string(value: f64) -> Option<String> {
    if value.is_nan() {
        None
    } else if value == f64::INFINITY {
        Some("+Inf".to_owned())
    } else if value == f64::NEG_INFINITY {
        Some("-Inf".to_owned())
    } else {
        Some(value.to_string())
    }
}

pub(super) fn relational_on_duplicate_value(
    expression: &ast::ExprNode,
    current: &HashMap<String, Option<String>>,
    incoming: &HashMap<String, Option<String>>,
) -> SessionResult<Option<String>> {
    // An INSERT ... SELECT assignment can refer to projected source columns
    // directly (for example `c2 = a2`). Keep target-column resolution first,
    // then expose source-only names to the ordinary expression evaluator.
    let mut evaluation_row = current.clone();
    for (column, value) in incoming {
        evaluation_row
            .entry(column.clone())
            .or_insert_with(|| value.clone());
    }
    if let ast::ExprKind::Binary { Op, L, R } = &expression.Kind
        && matches!(Op.as_str(), "+" | "-" | "*")
    {
        let left = crate::dml_runtime::EvalExpr(L, &evaluation_row, Some(incoming))?;
        let right = crate::dml_runtime::EvalExpr(R, &evaluation_row, Some(incoming))?;
        if let (Some(left), Some(right)) = (left.as_deref(), right.as_deref())
            && let (Ok(left), Ok(right)) = (
                astersql_types::vector::ParseVectorFloat32(left),
                astersql_types::vector::ParseVectorFloat32(right),
            )
        {
            let result = match Op.as_str() {
                "+" => left.Add(&right),
                "-" => left.Sub(&right),
                "*" => left.Mul(&right),
                _ => unreachable!("vector arithmetic operator checked above"),
            }
            .map_err(|error| session_error("compute ON DUPLICATE vector arithmetic", error))?;
            return Ok(Some(result.String()));
        }
    }
    if matches!(
        &expression.Kind,
        ast::ExprKind::Function { FnName, .. } if FnName.L != "values"
    ) {
        return relational_expression_value(expression, &evaluation_row);
    }
    crate::dml_runtime::EvalExpr(expression, &evaluation_row, Some(incoming))
}

pub(super) fn explain_vector_number(value: f32) -> String {
    let value = value as f64;
    if value != 0.0 && value.abs() >= 100.0 {
        let exponent = value.abs().log10().floor() as i32;
        let mantissa = value / 10_f64.powi(exponent);
        let mut mantissa = format!("{mantissa:.1}");
        if mantissa.ends_with(".0") {
            mantissa.truncate(mantissa.len() - 2);
        }
        return format!(
            "{mantissa}e{}{exponent:02}",
            if exponent >= 0 { "+" } else { "-" },
            exponent = exponent.abs()
        );
    }
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        let mut value = format!("{value:.1}");
        while value.ends_with('0') {
            value.pop();
        }
        value.trim_end_matches('.').to_owned()
    }
}

pub(super) fn explain_vector_literal(value: &str) -> SessionResult<String> {
    let vector = astersql_types::vector::ParseVectorFloat32(value)
        .map_err(|error| session_error("parse EXPLAIN vector literal", error))?;
    let shown = vector
        .Elements()
        .iter()
        .take(5)
        .map(|value| explain_vector_number(*value))
        .collect::<Vec<_>>();
    let suffix = (vector.Len() > 5)
        .then(|| format!(",({} more)...", vector.Len() - 5))
        .unwrap_or_default();
    Ok(format!("[{}{}]", shown.join(","), suffix))
}

pub(super) fn explain_vector_distance_projection(
    expression: &ast::ExprNode,
    database: &str,
    table: &str,
    output_column: usize,
) -> SessionResult<Option<String>> {
    let ast::ExprKind::Function { FnName, Args, .. } = &expression.Kind else {
        return Ok(None);
    };
    if !matches!(
        FnName.L.as_str(),
        "vec_cosine_distance"
            | "vec_l2_distance"
            | "vec_l1_distance"
            | "vec_negative_inner_product"
    ) || Args.len() != 2
    {
        return Ok(None);
    }
    let Some((column, vector_argument, column_first)) = (match (&Args[0].Kind, &Args[1].Kind) {
        (ast::ExprKind::Column(column), _) => Some((column, &Args[1], true)),
        (_, ast::ExprKind::Column(column)) => Some((column, &Args[0], false)),
        _ => None,
    }) else {
        return Ok(None);
    };
    let vector_text = match &vector_argument.Kind {
        ast::ExprKind::Value(value) => value.text(),
        ast::ExprKind::Function {
            FnName: constructor,
            Args,
            ..
        } if constructor.L == "vec_from_text" && Args.len() == 1 => {
            relational_expression_value(&Args[0], &HashMap::new())?.unwrap_or_default()
        }
        _ => return Ok(None),
    };
    let column = format!("{database}.{table}.{}", column.Name.L);
    let vector = explain_vector_literal(&vector_text)?;
    let arguments = if column_first {
        format!("{column}, {vector}")
    } else {
        format!("{vector}, {column}")
    };
    Ok(Some(format!(
        "{}({arguments})->Column#{output_column}",
        FnName.L
    )))
}

pub(super) fn relational_expression_is_vector(expression: &ast::ExprNode) -> bool {
    match &expression.Kind {
        ast::ExprKind::Function { FnName, .. } => {
            FnName.L.eq_ignore_ascii_case("vec_from_text")
                || FnName.L.starts_with("vec_")
                    && !FnName.L.eq_ignore_ascii_case("vec_dims")
                    && !FnName.L.ends_with("_distance")
                    && !FnName.L.eq_ignore_ascii_case("vec_l2_norm")
        }
        ast::ExprKind::Cast { Tp, .. } => {
            Tp.GetType() == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32
        }
        ast::ExprKind::Parentheses(inner) | ast::ExprKind::Collate { Expr: inner, .. } => {
            relational_expression_is_vector(inner)
        }
        _ => false,
    }
}

/// Format the runtime value of a SQL `HEX()` argument.
///
/// BIT columns are stored internally as fixed-width `0x...` markers so their
/// bytes survive row-codec round trips. MySQL treats BIT as a numeric argument
/// to `HEX()`, therefore that private padding must not leak into query results.
pub(super) fn relational_hex_value(argument: &ast::ExprNode, value: &str) -> String {
    if let Some(bytes) = super::row_codec::binary_runtime_bytes(value) {
        return bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    }
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        if matches!(argument.Kind, ast::ExprKind::Column(_)) {
            let significant = hex.trim_start_matches('0');
            return if significant.is_empty() {
                "0".to_owned()
            } else {
                significant.to_ascii_uppercase()
            };
        }
        return hex.to_ascii_uppercase();
    }
    if let Ok(number) = value.parse::<u64>() {
        return format!("{number:X}");
    }
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

/// Check an inline GROUPS specification before row evaluation, including empty
/// inputs. Referenced/named windows are checked after their existing resolution.
pub(super) fn pg_groups_window_spec(expression: &ast::ExprNode) -> SessionResult<()> {
    if let ast::ExprKind::WindowFunction { Spec, .. } = &expression.Kind
        && Spec.Name.L.is_empty()
        && Spec.Ref.L.is_empty()
        && Spec
            .Frame
            .as_ref()
            .is_some_and(|frame| frame.Type == ast::FrameType::Groups)
        && Spec.OrderBy.is_empty()
    {
        return Err(SessionError::new("GROUPS mode requires an ORDER BY clause"));
    }
    Ok(())
}

/// Validate the locally supported int4 offset-window signature before execution,
/// including empty inputs where runtime argument evaluation never occurs.
pub(super) fn pg_offset_window_signature(expression: &ast::ExprNode) -> SessionResult<()> {
    let ast::ExprKind::WindowFunction { Name, Args, .. } = &expression.Kind else {
        return Ok(());
    };
    if !matches!(Name.to_ascii_lowercase().as_str(), "lag" | "lead") {
        return Ok(());
    }
    let invalid = !(1..=3).contains(&Args.len())
        || Args.iter().any(|arg| {
            let mut arg = arg;
            while let ast::ExprKind::Parentheses(inner) = &arg.Kind {
                arg = inner;
            }
            match &arg.Kind {
                ast::ExprKind::Cast { Tp, .. } => {
                    use astersql_parser_mysql::r#type::*;
                    !matches!(Tp.GetType(), TypeTiny | TypeShort | TypeLong | TypeInt24)
                        || Tp.GetFlag() & IsBooleanFlag != 0
                }
                ast::ExprKind::Value(v) => matches!(
                    &v.Datum,
                    ast::ValueDatum::Bool(_)
                        | ast::ValueDatum::Float32(_)
                        | ast::ValueDatum::Float64(_)
                        | ast::ValueDatum::Decimal(_)
                ),
                _ => false,
            }
        });
    if invalid {
        fn input_type(arg: &ast::ExprNode) -> u8 {
            use astersql_parser_mysql::r#type::*;
            match &arg.Kind {
                ast::ExprKind::Parentheses(inner) | ast::ExprKind::Unary { V: inner, .. } => {
                    input_type(inner)
                }
                ast::ExprKind::Cast { Tp, .. } => {
                    if Tp.GetFlag() & IsBooleanFlag != 0 {
                        TypeTiny
                    } else {
                        Tp.GetType()
                    }
                }
                ast::ExprKind::Value(v) => match &v.Datum {
                    ast::ValueDatum::Bool(_) => TypeTiny,
                    ast::ValueDatum::Int64(_) | ast::ValueDatum::Uint64(_) => TypeLong,
                    ast::ValueDatum::Decimal(_) => TypeNewDecimal,
                    ast::ValueDatum::Float32(_) | ast::ValueDatum::Float64(_) => TypeDouble,
                    _ => TypeNull,
                },
                _ => TypeLong,
            }
        }
        return Err(super::function_diagnostics::no_matching_function(
            expression,
            &Args.iter().map(input_type).collect::<Vec<_>>(),
        ));
    }
    Ok(())
}

/// Derive the explicit identity needed by conditional text expressions. C and
/// POSIX share bytewise comparison but remain distinct explicit SQL collations.
/// An outer COLLATE overrides the child's derived identity; the analysis
/// visitor independently validates every inner conditional expression.
pub(super) fn pg_conditional_collation(
    expression: &ast::ExprNode,
) -> SessionResult<Option<String>> {
    match &expression.Kind {
        ast::ExprKind::Collate { Collation, .. }
            if matches!(Collation.as_str(), "C" | "POSIX" | "en_US.UTF-8") =>
        {
            Ok(Some(Collation.clone()))
        }
        ast::ExprKind::Parentheses(inner) => pg_conditional_collation(inner),
        ast::ExprKind::Cast {
            Expr: inner, Tp, ..
        } if Tp.PostgreSQLTextOid().is_some() => pg_conditional_collation(inner),
        ast::ExprKind::Binary { Op, L, R } if Op == "||" => {
            let left = pg_conditional_collation(L)?;
            let right = pg_conditional_collation(R)?;
            if left
                .as_ref()
                .zip(right.as_ref())
                .is_some_and(|(l, r)| l != r)
            {
                let error = super::function_diagnostics::PgFunctionError {
                    detail: None,
                    state: "42P21",
                    message: "collation mismatch between explicit collations".into(),
                    hint: None,
                    position: None,
                };
                return Err(SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                ));
            }
            Ok(left.or(right))
        }
        ast::ExprKind::Function { FnName, Args, .. }
            if matches!(
                FnName.L.as_str(),
                "coalesce" | "nullif" | "greatest" | "least"
            ) =>
        {
            let mut chosen = None;
            for arg in Args {
                if let Some(name) = pg_conditional_collation(arg)? {
                    if chosen.as_ref().is_some_and(|old| old != &name) {
                        let error = super::function_diagnostics::PgFunctionError {
                            detail: None,
                            state: "42P21",
                            message: "collation mismatch between explicit collations C and POSIX"
                                .into(),
                            hint: None,
                            position: Some(arg.node_text.OriginTextPosition() as usize),
                        };
                        return Err(SessionError::with_source(
                            error.to_string(),
                            astersql_errors::SharedError::new(error),
                        ));
                    }
                    chosen = Some(name);
                }
            }
            Ok(chosen)
        }
        _ => Ok(None),
    }
}

// Extrema use the existing PG common-type relation, retaining unknown
// provenance until every known operand has participated in selection.
pub(super) fn pg_extremum_common_type(
    inputs: impl Iterator<Item = astersql_parser_types::FieldType>,
) -> SessionResult<astersql_parser_types::FieldType> {
    use astersql_parser_mysql::r#type::TypeNull;
    let mut target = None;
    for input in inputs.filter(|tp| tp.GetType() != TypeNull) {
        target = Some(match target {
            None => input,
            Some(old) => super::query::pg_union_common_type(&old, &input)?,
        });
    }
    let mut target = match target {
        Some(tp) => tp,
        None => {
            let unknown = astersql_parser_types::NewFieldType(TypeNull);
            super::query::pg_union_common_type(&unknown, &unknown)?
        }
    };
    target.SetFlen(-1);
    target.SetDecimal(-1);
    Ok(target)
}

// Inputs have already passed through PG numeric parsing. Compare normalized
// decimal digits without rounding through DOUBLE or MySQL's bounded decimal.
fn pg_extremum_numeric_order(left: &str, right: &str) -> std::cmp::Ordering {
    let rank = |s: &str| match s {
        "-Infinity" => 0,
        "Infinity" => 2,
        "NaN" => 3,
        _ => 1,
    };
    let order = rank(left).cmp(&rank(right));
    if !order.is_eq() || rank(left) != 1 {
        return order;
    }
    let negative_left = left.starts_with('-');
    let negative_right = right.starts_with('-');
    if negative_left != negative_right {
        return negative_right.cmp(&negative_left);
    }
    let digits = |s: &str| {
        let (whole, fraction) = s
            .trim_start_matches('-')
            .split_once('.')
            .unwrap_or((s.trim_start_matches('-'), ""));
        (
            whole.trim_start_matches('0').to_owned(),
            fraction.trim_end_matches('0').to_owned(),
        )
    };
    let (li, lf) = digits(left);
    let (ri, rf) = digits(right);
    let order = li
        .len()
        .cmp(&ri.len())
        .then_with(|| li.cmp(&ri))
        .then_with(|| lf.cmp(&rf));
    if negative_left {
        order.reverse()
    } else {
        order
    }
}

/// Consume the analyzed int4 equality predicate through its formal factory.
pub(super) fn pg_distinct_value(
    operator: &str,
    values: [Option<String>; 2],
) -> SessionResult<Option<String>> {
    use astersql_expression::BuildContext;
    let args = values
        .into_iter()
        .map(|value| {
            let parsed = value
                .as_deref()
                .map(|v| v.parse::<i32>())
                .transpose()
                .map_err(|e| SessionError::new(e.to_string()))?;
            let mut a = parsed
                .map(|v| astersql_expression::NewInt64Const(i64::from(v)))
                .unwrap_or_else(astersql_expression::NewNull);
            a.RetType = Some(astersql_parser_types::NewFieldType(
                astersql_parser_mysql::r#type::TypeLong,
            ));
            Ok(Box::new(a) as Box<dyn astersql_expression::Expression>)
        })
        .collect::<SessionResult<Vec<_>>>()?;
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::new(
            astersql_expression_exprstatic::NewEvalContext(vec![
                astersql_expression_exprstatic::WithSQLDialect(ast::SqlDialect::PostgreSQL),
            ]),
        )),
    ]);
    let f = astersql_expression::NewFunctionBase(
        &context,
        operator,
        astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeTiny),
        args,
    )
    .map_err(|e| session_error("build PG DISTINCT predicate", e))?;
    let (value, null) = f
        .EvalInt(
            context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|e| SessionError::with_source(e.to_string(), e.into_shared()))?;
    Ok(relational_boolean_value((!null).then_some(value != 0)))
}

/// Consume the bound strict text || text signature through its formal factory.
pub(super) fn pg_text_concat_value(values: [Option<String>; 2]) -> SessionResult<Option<String>> {
    use astersql_expression::BuildContext;
    let args = values
        .into_iter()
        .map(|value| {
            let mut argument = value
                .as_deref()
                .map(astersql_expression::NewStrConst)
                .unwrap_or_else(astersql_expression::NewNull);
            let mut tp =
                astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeVarString);
            tp.SetPostgreSQLTextOid(25);
            argument.RetType = Some(tp);
            Box::new(argument) as Box<dyn astersql_expression::Expression>
        })
        .collect();
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::new(
            astersql_expression_exprstatic::NewEvalContext(vec![
                astersql_expression_exprstatic::WithSQLDialect(ast::SqlDialect::PostgreSQL),
            ]),
        )),
    ]);
    let function = astersql_expression::NewFunctionBase(
        &context,
        "||",
        astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeVarString),
        args,
    )
    .map_err(|error| session_error("build PG text concatenation", error))?;
    let (value, null) = function
        .EvalString(
            context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|error| SessionError::with_source(error.to_string(), error.into_shared()))?;
    Ok((!null).then_some(value))
}

/// Evaluate the already-bound numeric / numeric operator through its formal
/// factory. Operand text retains the full PG numeric domain, including specials.
pub(super) fn pg_numeric_divide_value(
    values: [Option<String>; 2],
) -> SessionResult<Option<String>> {
    use astersql_expression::BuildContext;
    let args = values
        .into_iter()
        .map(|value| {
            let mut argument = value
                .as_deref()
                .map(astersql_expression::NewStrConst)
                .unwrap_or_else(astersql_expression::NewNull);
            argument.RetType = Some(astersql_parser_types::NewFieldType(
                astersql_parser_mysql::r#type::TypeNewDecimal,
            ));
            Box::new(argument) as Box<dyn astersql_expression::Expression>
        })
        .collect();
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::new(
            astersql_expression_exprstatic::NewEvalContext(vec![
                astersql_expression_exprstatic::WithSQLDialect(ast::SqlDialect::PostgreSQL),
            ]),
        )),
    ]);
    let function = astersql_expression::NewFunctionBase(
        &context,
        "/",
        astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeNewDecimal),
        args,
    )
    .map_err(|error| session_error("build PG numeric division", error))?;
    let (value, null) = function
        .EvalString(
            context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|error| SessionError::with_source(error.to_string(), error.into_shared()))?;
    Ok((!null).then_some(value))
}

/// Consume the bound PG int4 signature through the shared expression factory.
/// Values come from the caller's recursive evaluation; they never choose the type.
pub(super) fn pg_int4_divide_value(values: [Option<String>; 2]) -> SessionResult<Option<String>> {
    use astersql_expression::BuildContext;
    let args = values
        .into_iter()
        .map(|value| {
            let mut argument = match value {
                Some(value) => astersql_expression::NewInt64Const(
                    value.parse::<i32>().map(i64::from).map_err(|error| {
                        session_error("parse bound int4 division operand", error)
                    })?,
                ),
                None => astersql_expression::NewNull(),
            };
            argument.RetType = Some(astersql_parser_types::NewFieldType(
                astersql_parser_mysql::r#type::TypeLong,
            ));
            Ok(Box::new(argument) as Box<dyn astersql_expression::Expression>)
        })
        .collect::<SessionResult<Vec<_>>>()?;
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::new(
            astersql_expression_exprstatic::NewEvalContext(vec![
                astersql_expression_exprstatic::WithSQLDialect(ast::SqlDialect::PostgreSQL),
            ]),
        )),
    ]);
    let function = astersql_expression::NewFunctionBase(
        &context,
        "/",
        astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeLong),
        args,
    )
    .map_err(|error| session_error("build PG int4 division", error))?;
    let (value, null) = function
        .EvalInt(
            context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|error| SessionError::with_source(error.to_string(), error.into_shared()))?;
    Ok((!null).then(|| value.to_string()))
}

/// Consume the bound PG int4 signature through the shared expression factory.
/// Values come from the caller's recursive evaluation; they never choose the type.
pub(super) fn pg_int4_unary_minus_value(value: Option<String>) -> SessionResult<Option<String>> {
    use astersql_expression::BuildContext;
    let args = [value]
        .into_iter()
        .map(|value| {
            let mut argument = match value {
                Some(value) => astersql_expression::NewInt64Const(
                    value.parse::<i32>().map(i64::from).map_err(|error| {
                        session_error("parse bound int4 unary minus operand", error)
                    })?,
                ),
                None => astersql_expression::NewNull(),
            };
            argument.RetType = Some(astersql_parser_types::NewFieldType(
                astersql_parser_mysql::r#type::TypeLong,
            ));
            Ok(Box::new(argument) as Box<dyn astersql_expression::Expression>)
        })
        .collect::<SessionResult<Vec<_>>>()?;
    let context = astersql_expression_exprstatic::NewExprContext(vec![
        astersql_expression_exprstatic::WithEvalCtx(Arc::new(
            astersql_expression_exprstatic::NewEvalContext(vec![
                astersql_expression_exprstatic::WithSQLDialect(ast::SqlDialect::PostgreSQL),
            ]),
        )),
    ]);
    let function = astersql_expression::NewFunctionBase(
        &context,
        "unaryminus",
        astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeLong),
        args,
    )
    .map_err(|error| session_error("build PG int4 unary minus", error))?;
    let (value, null) = function
        .EvalInt(
            context.GetEvalCtx(),
            astersql_expression::chunk::Row::default(),
        )
        .map_err(|error| SessionError::with_source(error.to_string(), error.into_shared()))?;
    Ok((!null).then(|| value.to_string()))
}

// Range-check bound PG int4 values only when their column is consumed. A
// virtual definition or calculated view projection may be scanned as text;
// selecting another column must not apply this column's integer conversion.
pub(super) fn pg_bound_column_value(
    name: &str,
    value: Option<String>,
) -> SessionResult<Option<String>> {
    let bound_int4 = PG_CAST_TABLE.with(|slot| {
        slot.borrow().as_ref().is_some_and(|table| {
            table.Columns.iter().any(|column| {
                column.Name.L == name
                    && ((column.PostgreSQLGenerated.is_some() && !column.GeneratedStored)
                        || (column.FieldType.IsPostgreSQLDeclaration()
                            && column.GetType() == astersql_parser_mysql::r#type::TypeLong))
            })
        })
    });
    if bound_int4 {
        astersql_expression::pg_cast_int4(value.as_deref())
            .map(|number| number.map(|n| n.to_string()))
            .map_err(|error| {
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            })
    } else {
        Ok(value)
    }
}

/// Invoke the formal SOUNDEX and masking signatures with the bytes and collation retained by
/// the relational row adapter. The metadata functions only build the signature.
pub(super) fn mysql_collated_builtin_value(
    expression: &ast::ExprNode,
    row: &HashMap<String, Option<String>>,
    mut evaluate: impl FnMut(&ast::ExprNode) -> SessionResult<Option<String>>,
) -> Option<SessionResult<Option<String>>> {
    use astersql_expression::{BuildContext, CollationInfo, ExprBox, mysql, types};

    fn scalar_args(expression: &ast::ExprNode) -> Option<(&str, &[ast::ExprNode])> {
        match &expression.Kind {
            ast::ExprKind::Function {
                FnName,
                Args,
                Schema,
            } if Schema.L.is_empty()
                && matches!(
                    FnName.L.as_str(),
                    "soundex" | "mask_full" | "mask_null" | "mask_partial" | "mask_date"
                ) =>
            {
                Some((&FnName.L, Args))
            }
            ast::ExprKind::Parentheses(inner) => scalar_args(inner),
            _ => None,
        }
    }

    let metadata = match &expression.Kind {
        ast::ExprKind::Function {
            FnName,
            Args,
            Schema,
        } if Schema.L.is_empty()
            && matches!(FnName.L.as_str(), "charset" | "collation" | "coercibility")
            && Args.len() == 1 =>
        {
            Some((FnName.L.as_str(), &Args[0]))
        }
        _ => None,
    };
    let (function, args) = scalar_args(metadata.map_or(expression, |(_, arg)| arg))?;

    fn build_signature(
        ctx: &dyn BuildContext,
        name: &str,
        args: &[ast::ExprNode],
        row: &HashMap<String, Option<String>>,
        evaluate: &mut impl FnMut(&ast::ExprNode) -> SessionResult<Option<String>>,
        need_value: bool,
    ) -> SessionResult<ExprBox> {
        let args = args
            .iter()
            .map(|arg| argument(ctx, arg, row, evaluate, need_value))
            .collect::<SessionResult<Vec<_>>>()?;
        astersql_expression::NewFunctionBase(
            ctx,
            name,
            *types::NewFieldType(mysql::TypeUnspecified),
            args,
        )
        .map_err(|e| session_error(&format!("build {}", name.to_ascii_uppercase()), e))
    }

    fn argument(
        ctx: &dyn BuildContext,
        expression: &ast::ExprNode,
        row: &HashMap<String, Option<String>>,
        evaluate: &mut impl FnMut(&ast::ExprNode) -> SessionResult<Option<String>>,
        need_value: bool,
    ) -> SessionResult<ExprBox> {
        use astersql_expression::{CoercibilityImplicit, Constant, SetCollationToExpression};

        if let Some((name, args)) = scalar_args(expression) {
            return build_signature(ctx, name, args, row, evaluate, need_value);
        }

        let string_type = |charset: &str, collate: &str| {
            let mut field_type = *types::NewFieldType(mysql::TypeVarString);
            field_type.SetCharset(charset.to_owned());
            field_type.SetCollate(collate.to_owned());
            field_type
        };
        let bytes = |text: String| binary_runtime_bytes(&text).unwrap_or_else(|| text.into_bytes());
        let (value, field, implicit) = match &expression.Kind {
            ast::ExprKind::Parentheses(inner) => {
                return argument(ctx, inner, row, evaluate, need_value);
            }
            ast::ExprKind::Collate { Expr, Collation } => {
                let arg = argument(ctx, Expr, row, evaluate, need_value)?;
                return SetCollationToExpression(ctx, arg, Collation, ctx.NewCollationEnabled())
                    .map_err(|e| session_error("derive SOUNDEX argument collation", e));
            }
            ast::ExprKind::IntroducedValue {
                Value,
                Charset,
                Collation,
                ..
            } => (
                Some(Value.as_bytes().to_vec()),
                string_type(Charset, Collation),
                false,
            ),
            ast::ExprKind::Value(literal) => {
                let bytes = match &literal.Datum {
                    ast::ValueDatum::Null => None,
                    ast::ValueDatum::Bool(value) => Some(vec![if *value { b'1' } else { b'0' }]),
                    ast::ValueDatum::Bytes(value)
                    | ast::ValueDatum::HexLiteral(value)
                    | ast::ValueDatum::BitLiteral(value) => Some(value.clone()),
                    _ => Some(literal.text().into_bytes()),
                };
                (bytes, literal.Type.clone(), false)
            }
            ast::ExprKind::Column(column) => {
                let name = if column.Table.L.is_empty() {
                    column.Name.L.clone()
                } else {
                    format!("{}.{}", column.Table.L, column.Name.L)
                };
                let collation = row
                    .get(&relational_string_column_marker(&name))
                    .or_else(|| row.get(&relational_string_column_marker(&column.Name.L)));
                let field = if let Some(collation) = collation {
                    collation
                        .as_deref()
                        .and_then(|name| {
                            astersql_parser_charset::charset::GetCollationByName(name).ok()
                        })
                        .map_or_else(
                            || string_type("utf8mb4", "utf8mb4_bin"),
                            |info| string_type(&info.CharsetName, &info.Name),
                        )
                } else {
                    *types::NewFieldType(mysql::TypeLonglong)
                };
                let value = if need_value {
                    evaluate(expression)?.map(bytes)
                } else {
                    Some(vec![])
                };
                (value, field, collation.is_some())
            }
            _ => {
                let field = relational_expression_type(expression, &Default::default());
                let value = if need_value {
                    evaluate(expression)?.map(bytes)
                } else {
                    Some(vec![])
                };
                (value, field, false)
            }
        };
        let mut datum = types::Datum::default();
        if let Some(value) = value {
            datum.SetBytesAsString(value, field.GetCollate().to_owned(), 0);
        }
        let constant = Constant::with_type(datum, field);
        if implicit {
            constant.SetCoercibility(CoercibilityImplicit);
        }
        Ok(Box::new(constant))
    }

    Some((|| {
        let context = astersql_expression_exprstatic::NewExprContext(vec![]);
        let signature = build_signature(
            &context,
            function,
            args,
            row,
            &mut evaluate,
            metadata.is_none(),
        )?;
        let eval = context.GetEvalCtx();
        if let Some((name, _)) = metadata {
            let tp = signature.GetType(eval);
            let value = match name {
                "charset" => tp.GetCharset().to_owned(),
                "collation" => tp.GetCollate().to_owned(),
                _ => signature.Coercibility().to_string(),
            };
            return Ok(Some(value));
        }
        let result = signature
            .Eval(eval, astersql_expression::chunk::Row::default())
            .map_err(|e| {
                session_error(&format!("evaluate {}", function.to_ascii_uppercase()), e)
            })?;
        if function != "soundex" {
            return datum_to_runtime_value(&result, None);
        }
        Ok((!result.IsNull()).then(|| bytes_to_runtime_string(result.GetBytes())))
    })())
}

pub(super) fn mysql_relational_pattern_value(
    expression: &ast::ExprNode,
    row: &HashMap<String, Option<String>>,
    mut evaluate: impl FnMut(&ast::ExprNode) -> SessionResult<Option<String>>,
) -> SessionResult<Option<String>> {
    let ast::ExprKind::Like {
        Expr,
        Pattern,
        Not,
        Escape,
        IsLike,
        ..
    } = &expression.Kind
    else {
        unreachable!("pattern expression checked by caller");
    };
    let Some((mut value, mut pattern)) = evaluate(Expr)?.zip(evaluate(Pattern)?) else {
        return Ok(None);
    };
    for value in [&mut value, &mut pattern] {
        if let Some(bytes) = binary_runtime_bytes(value)
            && let Ok(text) = String::from_utf8(bytes)
        {
            *value = text;
        }
    }
    let collation = [Expr, Pattern].into_iter().find_map(|operand| {
        let ast::ExprKind::Column(column) = &operand.Kind else {
            return None;
        };
        super::query::relational_column_collation(column, row)
    });
    let matched = if let Some(collation) = collation {
        if !IsLike {
            value.make_ascii_lowercase();
            pattern.make_ascii_lowercase();
        }
        let mut wildcard = astersql_util_collate::GetCollator(collation).Pattern();
        wildcard.Compile(
            &pattern,
            Escape.as_bytes().first().copied().unwrap_or(b'\\'),
        );
        wildcard.DoMatch(&value)
    } else {
        relational_like_with_escape(&pattern, &value, Escape.chars().next().unwrap_or('\\'))
    };
    Ok(relational_boolean_value(Some(if *Not {
        !matched
    } else {
        matched
    })))
}

/// Evaluate one scalar expression against a decoded relational row.
pub(super) fn relational_expression_value(
    expression: &ast::ExprNode,
    row: &HashMap<String, Option<String>>,
) -> SessionResult<Option<String>> {
    if matches!(expression.Kind, ast::ExprKind::Like { .. })
        && PG_CAST_TABLE.with(|slot| slot.borrow().is_some())
    {
        return pg_pattern_value(expression, |expr| relational_expression_value(expr, row));
    }
    if let Some(value) = pg_numeric_literal_value(expression) {
        return value.map(Some);
    }
    if !PG_CAST_TABLE.with(|slot| slot.borrow().is_some())
        && let Some(result) = mysql_collated_builtin_value(expression, row, |arg| {
            relational_expression_value(arg, row)
        })
    {
        return result;
    }
    match &expression.Kind {
        ast::ExprKind::ExplicitRow { .. } | ast::ExprKind::ImplicitRow { .. } => {
            super::pg_record::value(expression, row)
        }
        ast::ExprKind::Array { .. } => super::pg_array::value(expression, row),
        ast::ExprKind::IntroducedValue { Value, .. } => Ok(Some(Value.clone())),
        ast::ExprKind::Value(value) => Ok(match &value.Datum {
            ast::ValueDatum::Null => None,
            ast::ValueDatum::Bool(value) => Some(if *value { "1" } else { "0" }.to_owned()),
            _ => Some(value.text()),
        }),
        ast::ExprKind::Column(column) => pg_bound_column_value(
            &column.Name.L,
            row.get(&column.Name.L)
                .cloned()
                .ok_or_else(|| SessionError::new(format!("Unknown column '{}'", column.Name.O)))?,
        ),
        ast::ExprKind::Parentheses(inner) | ast::ExprKind::Collate { Expr: inner, .. } => {
            relational_expression_value(inner, row)
        }
        ast::ExprKind::Unary { Op, V } if Op == "+" => relational_expression_value(V, row)?
            .map(|value| {
                if value.parse::<i128>().is_ok() || value.parse::<f64>().is_ok() {
                    Ok(value)
                } else {
                    Err(SessionError::new("invalid unary numeric expression"))
                }
            })
            .transpose(),
        ast::ExprKind::Unary { Op, V }
            if Op == "-"
                && PG_CAST_TABLE.with(|slot| {
                    slot.borrow().as_ref().is_some_and(|table| {
                        super::query::pg_integer_literal_type(V)
                            .unwrap_or_else(|| relational_expression_type(V, table))
                            .GetType()
                            == astersql_parser_mysql::r#type::TypeLong
                    })
                }) =>
        {
            pg_int4_unary_minus_value(relational_expression_value(V, row)?)
        }
        ast::ExprKind::Unary { Op, V } if Op == "-" => relational_expression_value(V, row)?
            .map(|value| {
                if let Ok(value) = value.parse::<i128>() {
                    return value
                        .checked_neg()
                        .ok_or_else(|| SessionError::new("BIGINT value is out of range"))
                        .map(|value| value.to_string());
                }
                // MySQL coerces strings by their numeric prefix for unary
                // arithmetic.  A string without a numeric prefix (for
                // example `'a'`) therefore contributes zero plus a warning,
                // rather than aborting expression evaluation.
                let value = relational_numeric_prefix(&value).unwrap_or(0.0);
                Ok(relational_float_string(-value).unwrap_or_else(|| "0".to_owned()))
            })
            .transpose(),
        ast::ExprKind::Unary { Op, V } if Op == "~" => Ok(relational_expression_value(V, row)?
            .map(|value| {
                let numeric = relational_numeric_prefix(&value).unwrap_or(0.0) as u64;
                (!numeric).to_string()
            })),
        ast::ExprKind::Unary { Op, V } if Op.eq_ignore_ascii_case("not") || Op == "!" => {
            Ok(relational_boolean_value(
                relational_truth(relational_expression_value(V, row)?.as_deref())
                    .map(|value| !value),
            ))
        }
        ast::ExprKind::Binary { Op, L, R } if Op.eq_ignore_ascii_case("and") => {
            let left = relational_truth(relational_expression_value(L, row)?.as_deref());
            let right = relational_truth(relational_expression_value(R, row)?.as_deref());
            Ok(relational_boolean_value(match (left, right) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }))
        }
        ast::ExprKind::Binary { Op, L, R } if Op.eq_ignore_ascii_case("or") => {
            let left = relational_truth(relational_expression_value(L, row)?.as_deref());
            let right = relational_truth(relational_expression_value(R, row)?.as_deref());
            Ok(relational_boolean_value(match (left, right) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            }))
        }
        ast::ExprKind::Binary { Op, L, R }
            if matches!(Op.as_str(), "is distinct from" | "is not distinct from") =>
        {
            pg_distinct_value(
                Op,
                [
                    relational_expression_value(L, row)?,
                    relational_expression_value(R, row)?,
                ],
            )
        }
        ast::ExprKind::Binary { Op, L, R } if Op == "<=>" => {
            let left = relational_expression_value(L, row)?;
            let right = relational_expression_value(R, row)?;
            let equal = match (left.as_deref(), right.as_deref()) {
                (None, None) => true,
                (Some(left), Some(right)) => relational_compare(left, right).is_eq(),
                _ => false,
            };
            Ok(relational_boolean_value(Some(equal)))
        }
        ast::ExprKind::Binary { Op, L, R }
            if relational_row_items(L).is_some()
                && relational_row_items(R).is_some()
                && matches!(
                    Op.as_str(),
                    "=" | "==" | "!=" | "<>" | ">" | ">=" | "<" | "<="
                ) =>
        {
            let left = relational_row_items(L).expect("row shape checked");
            let right = relational_row_items(R).expect("row shape checked");
            if left.len() != right.len() {
                return Err(SessionError::new(
                    "Operand should contain the same number of columns",
                ));
            }
            let mut ordering = std::cmp::Ordering::Equal;
            for (left, right) in left.iter().zip(right) {
                let Some(left) = relational_expression_value(left, row)? else {
                    return Ok(None);
                };
                let Some(right) = relational_expression_value(right, row)? else {
                    return Ok(None);
                };
                ordering = relational_compare(&left, &right);
                if !ordering.is_eq() {
                    break;
                }
            }
            let matched = match Op.as_str() {
                "=" | "==" => ordering.is_eq(),
                "!=" | "<>" => !ordering.is_eq(),
                ">" => ordering.is_gt(),
                ">=" => ordering.is_ge(),
                "<" => ordering.is_lt(),
                "<=" => ordering.is_le(),
                _ => unreachable!("row comparison operator checked"),
            };
            Ok(relational_boolean_value(Some(matched)))
        }
        ast::ExprKind::Binary { Op, L, R }
            if matches!(
                Op.as_str(),
                "=" | "==" | "!=" | "<>" | ">" | ">=" | "<" | "<="
            ) =>
        {
            let left = relational_expression_value(L, row)?;
            let right = relational_expression_value(R, row)?;
            let compared = left.as_deref().zip(right.as_deref()).map(|(left, right)| {
                let ordering = relational_expression_compare(L, R, left, right, row);
                match Op.as_str() {
                    "=" | "==" => ordering.is_eq(),
                    "!=" | "<>" => !ordering.is_eq(),
                    ">" => ordering.is_gt(),
                    ">=" => ordering.is_ge(),
                    "<" => ordering.is_lt(),
                    "<=" => ordering.is_le(),
                    _ => unreachable!("comparison operator checked above"),
                }
            });
            Ok(relational_boolean_value(compared))
        }
        ast::ExprKind::Binary { Op, L, R } if matches!(Op.as_str(), "+" | "-" | "*") => {
            let Some(left) = relational_expression_value(L, row)? else {
                return Ok(None);
            };
            let Some(right) = relational_expression_value(R, row)? else {
                return Ok(None);
            };
            let left_is_vector = left.trim_start().starts_with('[');
            let right_is_vector = right.trim_start().starts_with('[');
            match (left_is_vector, right_is_vector) {
                (true, true) => {
                    let left = astersql_types::vector::ParseVectorFloat32(&left)
                        .map_err(|error| session_error("parse left vector operand", error))?;
                    let right = astersql_types::vector::ParseVectorFloat32(&right)
                        .map_err(|error| session_error("parse right vector operand", error))?;
                    let result = match Op.as_str() {
                        "+" => left.Add(&right),
                        "-" => left.Sub(&right),
                        "*" => left.Mul(&right),
                        _ => unreachable!("vector arithmetic operator checked above"),
                    }
                    .map_err(|error| session_error("compute vector arithmetic", error))?;
                    return Ok(Some(result.String()));
                }
                (true, false) | (false, true) => {
                    return Err(SessionError::new(
                        "vector arithmetic requires two VECTOR operands",
                    ));
                }
                (false, false) => {}
            }
            let left_text = if left.trim().is_empty() {
                "0"
            } else {
                left.trim()
            };
            let right_text = if right.trim().is_empty() {
                "0"
            } else {
                right.trim()
            };
            let (Ok(left_integer), Ok(right_integer)) =
                (left_text.parse::<i64>(), right_text.parse::<i64>())
            else {
                let left = left_text
                    .parse::<rust_decimal::Decimal>()
                    .map_err(|error| {
                        session_error("parse relational arithmetic left operand", error)
                    })?;
                let right = right_text
                    .parse::<rust_decimal::Decimal>()
                    .map_err(|error| {
                        session_error("parse relational arithmetic right operand", error)
                    })?;
                let value = match Op.as_str() {
                    "+" => left.checked_add(right),
                    "-" => left.checked_sub(right),
                    "*" => left.checked_mul(right),
                    _ => unreachable!("arithmetic operator checked above"),
                }
                .ok_or_else(|| SessionError::new("DECIMAL value is out of range"))?;
                return Ok(Some(value.normalize().to_string()));
            };
            let value = match Op.as_str() {
                "+" => left_integer.checked_add(right_integer),
                "-" => left_integer.checked_sub(right_integer),
                "*" => left_integer.checked_mul(right_integer),
                _ => unreachable!("arithmetic operator checked above"),
            }
            .ok_or_else(|| SessionError::new("integer overflow: BIGINT value is out of range"))?;
            if PG_CAST_TABLE.with(|slot| {
                slot.borrow().as_ref().is_some_and(|table| {
                    relational_expression_type(expression, table).GetType()
                        == astersql_parser_mysql::r#type::TypeLong
                })
            }) && i32::try_from(value).is_err()
            {
                return Err(pg_bytea_input_error("22003", "integer out of range"));
            }
            Ok(Some(value.to_string()))
        }
        ast::ExprKind::Binary { Op, L, R } if matches!(Op.as_str(), "%" | "mod" | "MOD") => {
            let Some(left) = relational_numeric_value(L, row)? else {
                return Ok(None);
            };
            let Some(right) = relational_numeric_value(R, row)? else {
                return Ok(None);
            };
            if right == 0 {
                return Ok(None);
            }
            let value = left
                .checked_rem(right)
                .ok_or_else(|| SessionError::new("BIGINT value is out of range"))?;
            Ok(Some(value.to_string()))
        }
        ast::ExprKind::Binary { Op, L, R } if Op == "||" => pg_text_concat_value([
            relational_expression_value(L, row)?,
            relational_expression_value(R, row)?,
        ]),
        ast::ExprKind::Binary { Op, L, R } if Op == "/" || Op.eq_ignore_ascii_case("div") => {
            // PG ordinary-table projections retain their bound column types in
            // this context. Keep int4 fallback division strict and integral,
            // without changing MySQL's decimal/NULL division semantics.
            let pg_int4 = Op == "/"
                && PG_CAST_TABLE.with(|slot| {
                    slot.borrow().as_ref().is_some_and(|table| {
                        [L.as_ref(), R.as_ref()].iter().all(|operand| {
                            super::query::pg_integer_literal_type(operand)
                                .unwrap_or_else(|| relational_expression_type(operand, table))
                                .GetType()
                                == astersql_parser_mysql::r#type::TypeLong
                        })
                    })
                });
            let pg_numeric = Op == "/"
                && PG_CAST_TABLE.with(|slot| {
                    slot.borrow().as_ref().is_some_and(|table| {
                        [L.as_ref(), R.as_ref()].iter().all(|operand| {
                            relational_expression_type(operand, table).GetType()
                                == astersql_parser_mysql::r#type::TypeNewDecimal
                        })
                    })
                });
            if pg_numeric {
                let left = relational_expression_value(L, row)?;
                let right = relational_expression_value(R, row)?;
                return pg_numeric_divide_value([left, right]);
            }
            if pg_int4 {
                let left = relational_expression_value(L, row)?;
                let right = relational_expression_value(R, row)?;
                return pg_int4_divide_value([left, right]);
            }
            if Op == "/"
                && let Some(precision) = BUILD_DIVISION_PRECISION.with(|slot| slot.get())
            {
                use astersql_types::decimal::mydecimal::{
                    DecimalDiv, DecimalError, ModeHalfUp, MyDecimal,
                };
                let Some((left, right)) =
                    relational_expression_value(L, row)?.zip(relational_expression_value(R, row)?)
                else {
                    return Ok(None);
                };
                // DOUBLE/scientific input retains the real arithmetic path.
                if !left.contains(['e', 'E']) && !right.contains(['e', 'E']) {
                    let mut lhs = MyDecimal::default();
                    let mut rhs = MyDecimal::default();
                    lhs.FromString(left.as_bytes())
                        .map_err(|e| session_error("parse build decimal dividend", e))?;
                    rhs.FromString(right.as_bytes())
                        .map_err(|e| session_error("parse build decimal divisor", e))?;
                    let mut quotient = MyDecimal::default();
                    match DecimalDiv(&lhs, &rhs, &mut quotient, precision as isize) {
                        Ok(()) | Err(DecimalError::Truncated) => {}
                        Err(DecimalError::DivByZero) => return Ok(None),
                        Err(error) => {
                            return Err(session_error("evaluate build decimal division", error));
                        }
                    }
                    let mut rounded = MyDecimal::default();
                    quotient
                        .Round(
                            &mut rounded,
                            (lhs.GetDigitsFrac() as i32 + precision).min(30) as isize,
                            ModeHalfUp,
                        )
                        .map_err(|e| session_error("round build decimal division", e))?;
                    return Ok(Some(
                        String::from_utf8(rounded.ToString())
                            .map_err(|e| session_error("render build decimal division", e))?,
                    ));
                }
            }
            let left = relational_expression_value(L, row)?
                .map(|value| {
                    value.parse::<f64>().map_err(|error| {
                        session_error("parse relational division left operand", error)
                    })
                })
                .transpose()?;
            let right = relational_expression_value(R, row)?
                .map(|value| {
                    value.parse::<f64>().map_err(|error| {
                        session_error("parse relational division right operand", error)
                    })
                })
                .transpose()?;
            let Some((left, right)) = left.zip(right) else {
                return Ok(None);
            };
            if right == 0.0 {
                return Ok(None);
            }
            if Op.eq_ignore_ascii_case("div") {
                return Ok(Some(((left / right).trunc() as i128).to_string()));
            }
            let value = left / right;
            Ok(Some(if value.fract() == 0.0 {
                format!("{value:.4}")
            } else {
                value.to_string()
            }))
        }
        ast::ExprKind::IsNull { Expr, Not } => {
            let is_null = relational_expression_value(Expr, row)?.is_none();
            Ok(relational_boolean_value(Some(if *Not {
                !is_null
            } else {
                is_null
            })))
        }
        ast::ExprKind::IsTruth {
            Expr, Not, True, ..
        } => {
            let truth = relational_truth(relational_expression_value(Expr, row)?.as_deref())
                .unwrap_or(false);
            let matched = if *True { truth } else { !truth };
            Ok(relational_boolean_value(Some(if *Not {
                !matched
            } else {
                matched
            })))
        }
        ast::ExprKind::InList {
            Expr, List, Not, ..
        } => {
            if let ast::ExprKind::Row(values) = &Expr.Kind {
                let value = values
                    .iter()
                    .map(|expression| relational_expression_value(expression, row))
                    .collect::<SessionResult<Vec<_>>>()?;
                let mut saw_null = value.iter().any(Option::is_none);
                for candidate in List {
                    let ast::ExprKind::Row(candidate_values) = &candidate.Kind else {
                        return Err(SessionError::new(
                            "Operand should contain the same number of columns",
                        ));
                    };
                    if candidate_values.len() != value.len() {
                        return Err(SessionError::new(
                            "Operand should contain the same number of columns",
                        ));
                    }
                    let candidate = candidate_values
                        .iter()
                        .map(|expression| relational_expression_value(expression, row))
                        .collect::<SessionResult<Vec<_>>>()?;
                    let mut matched = true;
                    let mut candidate_has_null = false;
                    for (left, right) in value.iter().zip(candidate.iter()) {
                        match (left.as_deref(), right.as_deref()) {
                            (Some(left), Some(right)) => {
                                if !relational_compare(left, right).is_eq() {
                                    matched = false;
                                    break;
                                }
                            }
                            _ => candidate_has_null = true,
                        }
                    }
                    if matched && !candidate_has_null {
                        return Ok(relational_boolean_value(Some(!*Not)));
                    }
                    saw_null |= matched && candidate_has_null;
                }
                return Ok(if saw_null {
                    None
                } else {
                    relational_boolean_value(Some(*Not))
                });
            }
            let Some(value) = relational_expression_value(Expr, row)? else {
                return Ok(None);
            };
            let mut saw_null = false;
            for candidate in List {
                let Some(candidate) = relational_expression_value(candidate, row)? else {
                    saw_null = true;
                    continue;
                };
                if relational_compare(&value, &candidate).is_eq() {
                    return Ok(relational_boolean_value(Some(!*Not)));
                }
            }
            Ok(if saw_null {
                None
            } else {
                relational_boolean_value(Some(*Not))
            })
        }
        ast::ExprKind::Between {
            Expr,
            Left,
            Right,
            Not,
        } => {
            let value = relational_expression_value(Expr, row)?;
            let left = relational_expression_value(Left, row)?;
            let right = relational_expression_value(Right, row)?;
            let Some((value, left, right)) = value
                .as_deref()
                .zip(left.as_deref())
                .zip(right.as_deref())
                .map(|((value, left), right)| (value, left, right))
            else {
                return Ok(None);
            };
            let matched =
                relational_compare(value, left).is_ge() && relational_compare(value, right).is_le();
            Ok(relational_boolean_value(Some(if *Not {
                !matched
            } else {
                matched
            })))
        }
        ast::ExprKind::Like { .. } => mysql_relational_pattern_value(expression, row, |operand| {
            relational_expression_value(operand, row)
        }),
        ast::ExprKind::Case {
            Value,
            WhenClauses,
            ElseClause,
        } => {
            let case_value = Value
                .as_ref()
                .map(|value| relational_expression_value(value, row))
                .transpose()?;
            for clause in WhenClauses {
                let matched = if let Some(case_value) = case_value.as_ref() {
                    let when_value = relational_expression_value(&clause.Expr, row)?;
                    case_value
                        .as_deref()
                        .zip(when_value.as_deref())
                        .is_some_and(|(case_value, when_value)| {
                            relational_compare(case_value, when_value).is_eq()
                        })
                } else {
                    relational_truth(relational_expression_value(&clause.Expr, row)?.as_deref())
                        == Some(true)
                };
                if matched {
                    return relational_expression_value(&clause.Result, row);
                }
            }
            ElseClause
                .as_ref()
                .map(|expression| relational_expression_value(expression, row))
                .unwrap_or(Ok(None))
        }
        ast::ExprKind::Cast {
            Expr,
            Tp,
            FunctionType,
            ..
        } => {
            if matches!(
                Tp.PostgreSQLArrayElement(),
                Some(
                    astersql_parser_types::PostgreSQLArrayElement::Int4
                        | astersql_parser_types::PostgreSQLArrayElement::Int8
                        | astersql_parser_types::PostgreSQLArrayElement::Int2
                        | astersql_parser_types::PostgreSQLArrayElement::Bool
                        | astersql_parser_types::PostgreSQLArrayElement::Varchar
                        | astersql_parser_types::PostgreSQLArrayElement::Bpchar
                        | astersql_parser_types::PostgreSQLArrayElement::Text
                        | astersql_parser_types::PostgreSQLArrayElement::Bytea
                        | astersql_parser_types::PostgreSQLArrayElement::Float4
                        | astersql_parser_types::PostgreSQLArrayElement::Float8
                        | astersql_parser_types::PostgreSQLArrayElement::Date
                        | astersql_parser_types::PostgreSQLArrayElement::Time
                        | astersql_parser_types::PostgreSQLArrayElement::Timestamp
                        | astersql_parser_types::PostgreSQLArrayElement::Timestamptz
                        | astersql_parser_types::PostgreSQLArrayElement::Interval
                        | astersql_parser_types::PostgreSQLArrayElement::Uuid
                        | astersql_parser_types::PostgreSQLArrayElement::Json
                        | astersql_parser_types::PostgreSQLArrayElement::Jsonb
                        | astersql_parser_types::PostgreSQLArrayElement::Numeric
                )
            ) {
                super::pg_array::validate_cast(Expr, Tp)?;
                return super::pg_array::cast_value(Expr, row, Tp, || {
                    relational_expression_value(Expr, row)
                });
            }
            if Tp.GetType() == astersql_parser_mysql::r#type::TypePgInt4Range {
                return pg_int4range_cast(relational_expression_value(Expr, row)?);
            }
            if Tp.GetType() == astersql_parser_mysql::r#type::TypePgNumRange {
                return pg_numrange_cast(relational_expression_value(Expr, row)?);
            }
            if Tp.GetType() == astersql_parser_mysql::r#type::TypePgJsonb {
                return super::pg_jsonb::cast_value(relational_expression_value(Expr, row)?);
            }
            if Tp.GetType() == astersql_parser_mysql::r#type::TypePgJson {
                return super::pg_json::cast_value(relational_expression_value(Expr, row)?);
            }
            if Tp.GetType() == astersql_parser_mysql::r#type::TypePgUuid {
                return super::pg_uuid::cast_value(relational_expression_value(Expr, row)?);
            }
            if let Some(result) = pg_boolean_relational_value(
                Expr,
                Tp,
                || relational_expression_value(Expr, row),
                Tp.GetFlag() & astersql_parser_mysql::r#type::IsBooleanFlag != 0
                    || matches!(
                        FunctionType,
                        ast::CastFunctionType::PostgreSQLInt2
                            | ast::CastFunctionType::PostgreSQLInt4
                            | ast::CastFunctionType::PostgreSQLInt8
                    ),
            ) {
                return result;
            }
            let source = PG_CAST_TABLE.with(|slot| {
                let empty = astersql_meta_model::TableInfo::default();
                relational_expression_type(Expr, slot.borrow().as_ref().unwrap_or(&empty))
            });
            if pg_text_bytea_pair(&source, Tp) {
                return pg_text_bytea_cast(relational_expression_value(Expr, row)?);
            }
            if let Some(value) = binary_cast_literal_value(Expr, Tp) {
                return Ok(Some(value));
            }
            if Tp.PostgreSQLTextOid().is_some() {
                return pg_text_relational_cast(
                    Expr,
                    row,
                    relational_expression_value(Expr, row)?,
                    Tp,
                    true,
                );
            }
            if *FunctionType == ast::CastFunctionType::PostgreSQLFloat8 {
                return pg_float8_relational_value(Expr, relational_expression_value(Expr, row)?);
            }
            if *FunctionType == ast::CastFunctionType::PostgreSQLFloat4 {
                return pg_float4_relational_value(Expr, relational_expression_value(Expr, row)?);
            }
            if *FunctionType == ast::CastFunctionType::PostgreSQLNumeric {
                return pg_numeric_source_value(Expr, relational_expression_value(Expr, row)?, Tp);
            }
            if matches!(
                FunctionType,
                ast::CastFunctionType::PostgreSQLInt2
                    | ast::CastFunctionType::PostgreSQLInt4
                    | ast::CastFunctionType::PostgreSQLInt8
            ) {
                return pg_integer_relational_value(
                    Expr,
                    relational_expression_value(Expr, row)?,
                    *FunctionType,
                );
            }
            let Some(value) = relational_expression_value(Expr, row)? else {
                return Ok(None);
            };
            let target = Tp.GetType();
            if target == astersql_parser_mysql::r#type::TypeTiDBVectorFloat32 {
                let vector = astersql_types::vector::ParseVectorFloat32(&value)
                    .map_err(|error| session_error("cast value as VECTOR", error))?;
                vector
                    .CheckDimsFitColumn(Tp.GetFlen() as i32)
                    .map_err(|error| SessionError::new(error.to_string()))?;
                return Ok(Some(vector.String()));
            }
            if relational_expression_is_vector(Expr)
                && !matches!(
                    target,
                    astersql_parser_mysql::r#type::TypeString
                        | astersql_parser_mysql::r#type::TypeVarchar
                        | astersql_parser_mysql::r#type::TypeVarString
                        | astersql_parser_mysql::r#type::TypeBlob
                        | astersql_parser_mysql::r#type::TypeTinyBlob
                        | astersql_parser_mysql::r#type::TypeMediumBlob
                        | astersql_parser_mysql::r#type::TypeLongBlob
                )
            {
                return Err(SessionError::new(format!(
                    "cannot cast VECTOR to {}",
                    Tp.InfoSchemaStr()
                )));
            }
            // Binary columns are carried through the relational runtime as a
            // hex marker to preserve arbitrary bytes.  CAST(... AS CHAR)
            // changes their SQL presentation back to text; leaking the marker
            // here made a BLOB primary-index read differ from TiDB.
            if matches!(
                target,
                astersql_parser_mysql::r#type::TypeString
                    | astersql_parser_mysql::r#type::TypeVarchar
                    | astersql_parser_mysql::r#type::TypeVarString
            ) && !astersql_parser_mysql::r#type::HasBinaryFlag(Tp.GetFlag())
            {
                return Ok(Some(display_runtime_value(value)));
            }
            Ok(Some(value))
        }
        ast::ExprKind::Function { FnName, Args, .. } => {
            let name = FnName.L.to_ascii_lowercase();
            match name.as_str() {
                // Relational predicates can contain deferred time functions as
                // well as constant SELECTs.  Evaluate them at statement time
                // so prepared range predicates such as `created < now(3)` do
                // not fail during execution.
                "now" | "current_timestamp" | "localtimestamp" | "utc_timestamp"
                    if Args.len() <= 1 =>
                {
                    let timestamp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs_f64();
                    let precision = Args
                        .first()
                        .map(|argument| {
                            relational_expression_value(argument, row)?
                                .unwrap_or_default()
                                .parse::<usize>()
                                .map_err(|error| session_error("parse NOW precision", error))
                        })
                        .transpose()?
                        .unwrap_or(0);
                    Ok(Some(format_unix_timestamp(timestamp, precision)))
                }
                "unix_timestamp" if Args.is_empty() => Ok(Some(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                        .to_string(),
                )),
                "if" if Args.len() == 3 => {
                    let condition =
                        relational_truth(relational_expression_value(&Args[0], row)?.as_deref())
                            .unwrap_or(false);
                    relational_expression_value(&Args[if condition { 1 } else { 2 }], row)
                }
                "sign" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let value = value
                        .parse::<rust_decimal::Decimal>()
                        .map_err(|error| session_error("parse SIGN argument", error))?;
                    Ok(Some(
                        if value.is_zero() {
                            "0"
                        } else if value.is_sign_negative() {
                            "-1"
                        } else {
                            "1"
                        }
                        .to_owned(),
                    ))
                }
                "hex" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    Ok(Some(relational_hex_value(&Args[0], &value)))
                }
                "coalesce" => {
                    for argument in Args {
                        if let Some(value) = relational_expression_value(argument, row)? {
                            // Selecting a text or varchar result requires bpchar's semantic
                            // conversion even though both runtime values are strings.
                            let target = PG_CAST_TABLE.with(|slot| {
                                let table = slot.borrow();
                                let table = table.as_ref()?;
                                let target = relational_expression_type(expression, table);
                                (matches!(target.PostgreSQLTextOid(), Some(25 | 1043))
                                    && relational_expression_type(argument, table)
                                        .PostgreSQLTextOid()
                                        == Some(1042))
                                .then_some(target)
                            });
                            if let Some(target) = target {
                                return pg_text_relational_cast(
                                    argument,
                                    row,
                                    Some(value),
                                    &target,
                                    false,
                                );
                            }
                            return Ok(Some(value));
                        }
                    }
                    Ok(None)
                }
                "ifnull" if Args.len() == 2 => {
                    if let Some(value) = relational_expression_value(&Args[0], row)? {
                        Ok(Some(value))
                    } else {
                        relational_expression_value(&Args[1], row)
                    }
                }
                "nullif" if Args.len() == 2 => {
                    let left = relational_expression_value(&Args[0], row)?;
                    let right = relational_expression_value(&Args[1], row)?;
                    let bytewise = PG_CAST_TABLE.with(|slot| slot.borrow().is_some())
                        && pg_conditional_collation(expression)?.is_some();
                    if left
                        .as_deref()
                        .zip(right.as_deref())
                        .is_some_and(|(left, right)| {
                            if bytewise {
                                left == right
                            } else {
                                relational_compare(left, right).is_eq()
                            }
                        })
                    {
                        Ok(None)
                    } else {
                        Ok(left)
                    }
                }
                "interval" if Args.len() >= 2 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(Some("-1".to_owned()));
                    };
                    let mut index = 0;
                    for candidate in &Args[1..] {
                        let candidate = relational_expression_value(candidate, row)?;
                        if candidate.as_deref().is_some_and(|candidate| {
                            match (
                                value.trim().parse::<i128>(),
                                candidate.trim().parse::<i128>(),
                            ) {
                                (Ok(value), Ok(candidate)) => value < candidate,
                                _ => {
                                    relational_numeric_prefix(&value).unwrap_or_default()
                                        < relational_numeric_prefix(candidate).unwrap_or_default()
                                }
                            }
                        }) {
                            break;
                        }
                        index += 1;
                    }
                    Ok(Some(index.to_string()))
                }
                "greatest" | "least" if !Args.is_empty() => {
                    let postgres = PG_CAST_TABLE.with(|slot| slot.borrow().is_some());
                    let target = if postgres {
                        Some(PG_CAST_TABLE.with(|slot| {
                            let table = slot.borrow();
                            let table = table.as_ref().expect("PG expression context");
                            pg_extremum_common_type(Args.iter().map(|arg| {
                                let mut arg = arg;
                                while let ast::ExprKind::Parentheses(inner) = &arg.Kind {
                                    arg = inner;
                                }
                                let unknown = matches!(&arg.Kind,
                                    ast::ExprKind::Value(value) if matches!(value.Datum,
                                        ast::ValueDatum::Null | ast::ValueDatum::String(_)));
                                if unknown {
                                    astersql_parser_types::NewFieldType(
                                        astersql_parser_mysql::r#type::TypeNull,
                                    )
                                } else {
                                    relational_expression_type(arg, table)
                                }
                            }))
                        })?)
                    } else {
                        None
                    };
                    let string_mode = target.as_ref().map_or_else(
                        || {
                            Args.iter()
                                .any(|arg| relational_expression_is_string(arg, row))
                        },
                        |tp| tp.PostgreSQLTextOid().is_some(),
                    );
                    let mut selected: Option<String> = None;
                    for argument in Args {
                        let Some(mut value) = relational_expression_value(argument, row)? else {
                            if postgres {
                                continue;
                            }
                            return Ok(None);
                        };
                        let exact_numeric = target.as_ref().is_some_and(|tp| {
                            matches!(
                                tp.GetType(),
                                astersql_parser_mysql::r#type::TypeLong
                                    | astersql_parser_mysql::r#type::TypeNewDecimal
                            )
                        });
                        if exact_numeric {
                            let numeric = astersql_parser_types::NewFieldType(
                                astersql_parser_mysql::r#type::TypeNewDecimal,
                            );
                            value = pg_numeric_relational_value(Some(value), &numeric)?
                                .expect("non-NULL numeric");
                        }
                        let replace = selected.as_ref().is_none_or(|current| {
                            let ordering = if string_mode {
                                value.cmp(current)
                            } else if exact_numeric {
                                pg_extremum_numeric_order(&value, current)
                            } else {
                                relational_compare(&value, current)
                            };
                            if name == "greatest" {
                                ordering.is_gt()
                            } else {
                                ordering.is_lt()
                            }
                        });
                        if replace {
                            selected = Some(value);
                        }
                    }
                    Ok(selected)
                }
                "upper" | "ucase" if Args.len() == 1 => {
                    Ok(relational_expression_value(&Args[0], row)?
                        .map(|value| value.to_uppercase()))
                }
                "lower" | "lcase" if Args.len() == 1 => {
                    Ok(relational_expression_value(&Args[0], row)?
                        .map(|value| value.to_lowercase()))
                }
                "concat" => {
                    // PG CONCAT ignores NULL inputs; the MySQL signature remains strict.
                    let postgres = PG_CAST_TABLE.with(|slot| slot.borrow().is_some());
                    let mut value = String::new();
                    for argument in Args {
                        let Some(part) = relational_expression_value(argument, row)? else {
                            if postgres {
                                continue;
                            }
                            return Ok(None);
                        };
                        value.push_str(&part);
                    }
                    Ok(Some(value))
                }
                "elt" | "lpad" | "timestampadd" => {
                    crate::dml_runtime::EvalExpr(expression, row, None)
                }
                "repeat" if Args.len() == 2 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(count) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let count = count
                        .parse::<usize>()
                        .map_err(|error| session_error("parse REPEAT count", error))?;
                    Ok(Some(value.repeat(count)))
                }
                "unhex" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    if value.len() % 2 != 0 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Ok(None);
                    }
                    let mut bytes = Vec::with_capacity(value.len() / 2);
                    for pair in value.as_bytes().chunks(2) {
                        let high = (pair[0] as char).to_digit(16).unwrap_or_default();
                        let low = (pair[1] as char).to_digit(16).unwrap_or_default();
                        bytes.push(((high << 4) | low) as u8);
                    }
                    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                }
                "length" | "octet_length" if Args.len() == 1 => {
                    Ok(relational_expression_value(&Args[0], row)?.map(|value| {
                        super::row_codec::binary_runtime_bytes(&value)
                            .map_or(value.len(), |bytes| bytes.len())
                            .to_string()
                    }))
                }
                "hex" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    Ok(Some(relational_hex_value(&Args[0], &value)))
                }
                "benchmark" if Args.len() == 2 => {
                    let Some(count) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let count = count
                        .parse::<i64>()
                        .map_err(|error| session_error("parse BENCHMARK count", error))?;
                    if count > 0 {
                        for _ in 0..count {
                            let _ = relational_expression_value(&Args[1], row)?;
                        }
                    }
                    Ok(Some("0".to_owned()))
                }
                "date" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    Ok(parse_runtime_datetime(&value)
                        .map(|datetime| datetime.date().format("%Y-%m-%d").to_string()))
                }
                "year" | "month" | "quarter" | "dayofmonth" | "day" | "dayofyear" | "weekday"
                | "dayofweek"
                    if Args.len() == 1 =>
                {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    if value.starts_with("0000-") {
                        return Ok(Some("0".to_owned()).filter(|_| {
                            matches!(name.as_str(), "year" | "month" | "dayofmonth" | "day")
                        }));
                    }
                    let Some(datetime) = parse_runtime_datetime(&value) else {
                        return Ok(None);
                    };
                    let number = match name.as_str() {
                        "year" => i64::from(datetime.year()),
                        "month" => i64::from(datetime.month()),
                        "quarter" => i64::from((datetime.month() - 1) / 3 + 1),
                        "dayofmonth" | "day" => i64::from(datetime.day()),
                        "dayofyear" => i64::from(datetime.ordinal()),
                        "weekday" => i64::from(datetime.weekday().num_days_from_monday()),
                        "dayofweek" => i64::from(datetime.weekday().num_days_from_sunday() + 1),
                        _ => unreachable!("date part function checked"),
                    };
                    Ok(Some(number.to_string()))
                }
                "time" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some((hours, minutes, seconds, micros)) = runtime_time_components(&value)
                    else {
                        return Ok(None);
                    };
                    if hours.unsigned_abs() > 838 {
                        return Ok(None);
                    }
                    let sign = if hours < 0 { "-" } else { "" };
                    Ok(Some(if micros == 0 {
                        format!("{sign}{:02}:{minutes:02}:{seconds:02}", hours.abs())
                    } else {
                        format!(
                            "{sign}{:02}:{minutes:02}:{seconds:02}.{micros:06}",
                            hours.abs()
                        )
                    }))
                }
                "hour" | "minute" | "second" | "microsecond" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some((hours, minutes, seconds, micros)) = runtime_time_components(&value)
                    else {
                        return Ok(None);
                    };
                    let number = match name.as_str() {
                        "hour" => hours,
                        "minute" => minutes,
                        "second" => seconds,
                        "microsecond" => i64::from(micros),
                        _ => unreachable!("time part function checked"),
                    };
                    Ok(Some(number.to_string()))
                }
                "datediff" if Args.len() == 2 => {
                    let Some(left) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(right) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    Ok(parse_runtime_datetime(&left)
                        .zip(parse_runtime_datetime(&right))
                        .map(|(left, right)| {
                            left.date()
                                .signed_duration_since(right.date())
                                .num_days()
                                .to_string()
                        }))
                }
                "last_day" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(datetime) = parse_runtime_datetime(&value) else {
                        return Ok(None);
                    };
                    let (year, month) = if datetime.month() == 12 {
                        (datetime.year() + 1, 1)
                    } else {
                        (datetime.year(), datetime.month() + 1)
                    };
                    Ok(chrono::NaiveDate::from_ymd_opt(year, month, 1)
                        .and_then(|next| next.pred_opt())
                        .map(|date| date.format("%Y-%m-%d").to_string()))
                }
                "version" => {
                    use astersql_expression::BuildContext;
                    astersql_expression::formal_registry::VerifyArgsWrapper("version", Args.len())
                        .map_err(|error| session_error("validate native VERSION", error))?;
                    let context = astersql_expression_exprstatic::NewExprContext(vec![]);
                    let built = astersql_expression::NewFunctionBase(
                        &context,
                        "version",
                        *astersql_expression::types::NewFieldType(
                            astersql_parser_mysql::r#type::TypeVarString,
                        ),
                        vec![],
                    )
                    .map_err(|error| session_error("build native VERSION", error))?;
                    let (value, null) = built
                        .EvalString(
                            context.GetEvalCtx(),
                            astersql_expression::chunk::Row::default(),
                        )
                        .map_err(|error| session_error("evaluate native VERSION", error))?;
                    Ok((!null).then_some(value))
                }
                "tidb_version" => {
                    astersql_expression::formal_registry::VerifyArgsWrapper(
                        "tidb_version",
                        Args.len(),
                    )
                    .map_err(|error| session_error("validate TIDB_VERSION arguments", error))?;
                    Ok(Some(astersql_expression::tidb_version()))
                }
                "timestamp" if Args.len() == 1 => relational_expression_value(&Args[0], row)?
                    .map(|value| super::mysql_timestamp::timestamp_function(&value))
                    .transpose(),
                "date_format" if Args.len() == 2 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(format) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let context = astersql_types::time::BasicTimeContext::default();
                    let parsed = astersql_types::time::ParseDatetime(&context, &value)
                        .map_err(|error| session_error("parse DATE_FORMAT value", error))?;
                    parsed
                        .DateFormat(&format)
                        .map(Some)
                        .map_err(|error| session_error("format DATE_FORMAT value", error))
                }
                "extract" if Args.len() == 2 => {
                    let ast::ExprKind::TimeUnit(unit) = Args[0].Kind else {
                        return Err(SessionError::new(
                            "EXTRACT first argument must be a time unit",
                        ));
                    };
                    let Some(value) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let (date, time) = value
                        .split_once(' ')
                        .map_or(("", value.as_str()), |(date, time)| (date, time));
                    let date_parts = date
                        .split('-')
                        .map(|part| part.parse::<i64>().unwrap_or_default())
                        .collect::<Vec<_>>();
                    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
                    let time_parts = clock
                        .split(':')
                        .map(|part| part.parse::<i64>().unwrap_or_default())
                        .collect::<Vec<_>>();
                    let year = date_parts.first().copied().unwrap_or_default();
                    let month = date_parts.get(1).copied().unwrap_or_default();
                    let day = date_parts.get(2).copied().unwrap_or_default();
                    let hour = time_parts.first().copied().unwrap_or_default();
                    let minute = time_parts.get(1).copied().unwrap_or_default();
                    let second = time_parts.get(2).copied().unwrap_or_default();
                    let microsecond = format!("{fraction:0<6}")
                        .chars()
                        .take(6)
                        .collect::<String>()
                        .parse::<i64>()
                        .unwrap_or_default();
                    let unit = format!("{unit:?}").to_ascii_lowercase();
                    let result = match unit.as_str() {
                        "year" => year,
                        "quarter" => (month + 2) / 3,
                        "yearmonth" | "year_month" => year * 100 + month,
                        "month" => month,
                        "week" => 0,
                        "day" => day,
                        "dayhour" | "day_hour" => day * 100 + hour,
                        "dayminute" | "day_minute" => day * 10_000 + hour * 100 + minute,
                        "daysecond" | "day_second" => {
                            day * 1_000_000 + hour * 10_000 + minute * 100 + second
                        }
                        "daymicrosecond" | "day_microsecond" => {
                            day * 1_000_000_000_000
                                + hour * 10_000_000_000
                                + minute * 100_000_000
                                + second * 1_000_000
                                + microsecond
                        }
                        "hour" => hour,
                        "hourminute" | "hour_minute" => hour * 100 + minute,
                        "hoursecond" | "hour_second" => hour * 10_000 + minute * 100 + second,
                        "hourmicrosecond" | "hour_microsecond" => {
                            hour * 10_000_000_000
                                + minute * 100_000_000
                                + second * 1_000_000
                                + microsecond
                        }
                        "minute" => minute,
                        "minutesecond" | "minute_second" => minute * 100 + second,
                        "minutemicrosecond" | "minute_microsecond" => {
                            minute * 100_000_000 + second * 1_000_000 + microsecond
                        }
                        "second" => second,
                        "secondmicrosecond" | "second_microsecond" => {
                            second * 1_000_000 + microsecond
                        }
                        "microsecond" => microsecond,
                        _ => return Err(SessionError::new("unsupported EXTRACT time unit")),
                    };
                    Ok(Some(result.to_string()))
                }
                "timestampdiff" if Args.len() == 3 => {
                    let ast::ExprKind::TimeUnit(unit) = Args[0].Kind else {
                        return Err(SessionError::new(
                            "TIMESTAMPDIFF first argument must be a time unit",
                        ));
                    };
                    let Some(left) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let Some(right) = relational_expression_value(&Args[2], row)? else {
                        return Ok(None);
                    };
                    let context = astersql_types::time::BasicTimeContext::default();
                    let left = astersql_types::time::ParseDatetime(&context, &left)
                        .map_err(|error| session_error("parse TIMESTAMPDIFF left", error))?;
                    let right = astersql_types::time::ParseDatetime(&context, &right)
                        .map_err(|error| session_error("parse TIMESTAMPDIFF right", error))?;
                    Ok(Some(
                        astersql_types::time::TimestampDiff(
                            &format!("{unit:?}").to_ascii_uppercase(),
                            left,
                            right,
                        )
                        .to_string(),
                    ))
                }
                "period_add" | "period_diff" if Args.len() == 2 => {
                    let Some(left) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(right) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let period_to_month = |period: i64| {
                        let year = period / 100;
                        let month = period % 100;
                        year * 12 + month - 1
                    };
                    let left = relational_numeric_prefix(&left).unwrap_or_default() as i64;
                    let right = relational_numeric_prefix(&right).unwrap_or_default() as i64;
                    if name == "period_diff" {
                        Ok(Some(
                            (period_to_month(left) - period_to_month(right)).to_string(),
                        ))
                    } else {
                        let month = period_to_month(left) + right;
                        Ok(Some(format!(
                            "{}{:02}",
                            month.div_euclid(12),
                            month.rem_euclid(12) + 1
                        )))
                    }
                }
                "json_extract" if Args.len() >= 2 => {
                    let Some(document) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    // Keep parse failures distinct from binary-JSON construction
                    // errors, matching Go's string-to-JSON cast error identity.
                    let parsed: serde_json::Value =
                        serde_json::from_str(&document).map_err(|error| {
                            let detail = if document.is_empty() {
                                "The document is empty".to_owned()
                            } else {
                                error.to_string()
                            };
                            let error = astersql_util_dbterror::ClassJSON
                                .NewStd(astersql_errno::errcode::ErrInvalidJSONText)
                                .GenWithStackByArgs(&[detail.into()]);
                            SessionError::with_source(error.to_string(), error)
                        })?;
                    let document = astersql_types::json_functions::CreateBinaryJSON(parsed)
                        .map_err(|error| session_error("build JSON_EXTRACT document", error))?;
                    let mut paths = Vec::with_capacity(Args.len() - 1);
                    for argument in &Args[1..] {
                        let Some(path) = relational_expression_value(argument, row)? else {
                            return Ok(None);
                        };
                        // Parse each reached path before evaluating the next arm:
                        // a later NULL cannot erase an earlier invalid path (Go
                        // builtinJSONExtractSig.evalJSON). Use the existing full
                        // parser's real position rather than guessing from text.
                        astersql_types::json_path::ParseJSONPathExpr(&path).map_err(|error| {
                            let error = astersql_util_dbterror::ClassJSON
                                .NewStd(astersql_errno::errcode::ErrInvalidJSONPath)
                                .GenWithStackByArgs(&[error.position().into()]);
                            SessionError::with_source(error.to_string(), error)
                        })?;
                        paths.push(path);
                    }
                    let paths = paths.iter().map(String::as_str).collect::<Vec<_>>();
                    astersql_expression::builtin_json::json_extract(&document, &paths)
                        .map_err(|error| SessionError::new(error.to_string()))?
                        .map(|value| {
                            astersql_types::json_functions::BinaryJSONToSerde(&value)
                                .map(|value| format_mysql_json(&value))
                                .map_err(|error| SessionError::new(error.to_string()))
                        })
                        .transpose()
                }
                "json_array" => {
                    let mut values = Vec::with_capacity(Args.len());
                    for argument in Args {
                        let value = match &argument.Kind {
                            ast::ExprKind::Value(value) => match &value.Datum {
                                ast::ValueDatum::Null => None,
                                ast::ValueDatum::Bool(value) => {
                                    Some(serde_json::Value::Bool(*value))
                                }
                                ast::ValueDatum::Int64(value) => {
                                    Some(serde_json::Value::Number((*value).into()))
                                }
                                ast::ValueDatum::Uint64(value) => {
                                    Some(serde_json::Value::Number((*value).into()))
                                }
                                ast::ValueDatum::Float32(bits) => {
                                    serde_json::Number::from_f64(f64::from(f32::from_bits(*bits)))
                                        .map(serde_json::Value::Number)
                                }
                                ast::ValueDatum::Float64(bits) => {
                                    serde_json::Number::from_f64(f64::from_bits(*bits))
                                        .map(serde_json::Value::Number)
                                }
                                ast::ValueDatum::Decimal(value) => serde_json::from_str(value)
                                    .ok()
                                    .or_else(|| Some(serde_json::Value::String(value.clone()))),
                                ast::ValueDatum::String(value) => {
                                    Some(serde_json::Value::String(value.clone()))
                                }
                                ast::ValueDatum::Bytes(value)
                                | ast::ValueDatum::BitLiteral(value)
                                | ast::ValueDatum::HexLiteral(value) => {
                                    Some(serde_json::Value::String(
                                        String::from_utf8_lossy(value).into_owned(),
                                    ))
                                }
                            },
                            _ => relational_expression_value(argument, row)?.map(|value| {
                                serde_json::from_str(&value)
                                    .unwrap_or(serde_json::Value::String(value))
                            }),
                        }
                        .map(astersql_types::json_functions::CreateBinaryJSON)
                        .transpose()
                        .map_err(|error| SessionError::new(error.to_string()))?;
                        values.push(value);
                    }
                    let value = astersql_expression::builtin_json::json_array(&values)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    let value = astersql_types::json_functions::BinaryJSONToSerde(&value)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    Ok(Some(format_mysql_json(&value)))
                }
                "json_array_append" if Args.len() >= 3 && Args.len() % 2 == 1 => {
                    let Some(document) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let document =
                        astersql_types::json_functions::ParseBinaryJSONFromString(&document)
                            .map_err(|error| {
                                SessionError::new(format!(
                                    "[types:3140]Invalid JSON text in argument to function \
                                     json_array_append: {error}"
                                ))
                            })?;
                    let mut pairs = Vec::with_capacity((Args.len() - 1) / 2);
                    for pair in Args[1..].chunks_exact(2) {
                        let Some(path) = relational_expression_value(&pair[0], row)? else {
                            return Ok(None);
                        };
                        let value = match &pair[1].Kind {
                            ast::ExprKind::Value(value) => match &value.Datum {
                                ast::ValueDatum::Null => None,
                                ast::ValueDatum::Bool(value) => {
                                    Some(serde_json::Value::Bool(*value))
                                }
                                ast::ValueDatum::Int64(value) => {
                                    Some(serde_json::Value::Number((*value).into()))
                                }
                                ast::ValueDatum::Uint64(value) => {
                                    Some(serde_json::Value::Number((*value).into()))
                                }
                                ast::ValueDatum::Float32(bits) => {
                                    serde_json::Number::from_f64(f64::from(f32::from_bits(*bits)))
                                        .map(serde_json::Value::Number)
                                }
                                ast::ValueDatum::Float64(bits) => {
                                    serde_json::Number::from_f64(f64::from_bits(*bits))
                                        .map(serde_json::Value::Number)
                                }
                                ast::ValueDatum::Decimal(value) => serde_json::from_str(value)
                                    .ok()
                                    .or_else(|| Some(serde_json::Value::String(value.clone()))),
                                ast::ValueDatum::String(value) => {
                                    Some(serde_json::Value::String(value.clone()))
                                }
                                ast::ValueDatum::Bytes(value)
                                | ast::ValueDatum::BitLiteral(value)
                                | ast::ValueDatum::HexLiteral(value) => {
                                    Some(serde_json::Value::String(
                                        String::from_utf8_lossy(value).into_owned(),
                                    ))
                                }
                            },
                            _ => relational_expression_value(&pair[1], row)?.map(|value| {
                                serde_json::from_str(&value)
                                    .unwrap_or(serde_json::Value::String(value))
                            }),
                        }
                        .map(astersql_types::json_functions::CreateBinaryJSON)
                        .transpose()
                        .map_err(|error| SessionError::new(error.to_string()))?;
                        pairs.push((path, value));
                    }
                    let pairs = pairs
                        .iter()
                        .map(|(path, value)| (path.as_str(), value.clone()))
                        .collect::<Vec<_>>();
                    let value =
                        astersql_expression::builtin_json::json_array_append(&document, &pairs)
                            .map_err(|error| SessionError::new(error.to_string()))?;
                    let value = astersql_types::json_functions::BinaryJSONToSerde(&value)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    Ok(Some(format_mysql_json(&value)))
                }
                "json_merge_patch" if Args.len() >= 2 => {
                    let mut documents = Vec::with_capacity(Args.len());
                    for argument in Args {
                        let Some(value) = relational_expression_value(argument, row)? else {
                            documents.push(None);
                            continue;
                        };
                        let parsed = serde_json::from_str(&value).map_err(|error| {
                            SessionError::new(format!(
                                "[types:3140]Invalid JSON text in argument to function \
                                 json_merge_patch: {error}"
                            ))
                        })?;
                        documents.push(Some(
                            astersql_types::json_functions::CreateBinaryJSON(parsed)
                                .map_err(|error| SessionError::new(error.to_string()))?,
                        ));
                    }
                    let references = documents.iter().map(Option::as_ref).collect::<Vec<_>>();
                    astersql_types::json_functions::MergePatchBinaryJSON(&references)
                        .map_err(|error| SessionError::new(error.to_string()))?
                        .map(|value| {
                            astersql_types::json_functions::BinaryJSONToSerde(&value)
                                .map(|value| format_mysql_json(&value))
                                .map_err(|error| SessionError::new(error.to_string()))
                        })
                        .transpose()
                }
                "member of" | "member_of" if Args.len() == 2 => {
                    let Some(target_text) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(document_text) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let target = match &Args[0].Kind {
                        ast::ExprKind::Value(value) => match &value.Datum {
                            ast::ValueDatum::Null => return Ok(None),
                            ast::ValueDatum::Bool(value) => serde_json::Value::Bool(*value),
                            ast::ValueDatum::Int64(value) => serde_json::Value::from(*value),
                            ast::ValueDatum::Uint64(value) => serde_json::Value::from(*value),
                            ast::ValueDatum::Float32(bits) => {
                                serde_json::Value::from(f32::from_bits(*bits))
                            }
                            ast::ValueDatum::Float64(bits) => {
                                serde_json::Value::from(f64::from_bits(*bits))
                            }
                            ast::ValueDatum::Decimal(value) => serde_json::from_str(value)
                                .map_err(|error| {
                                    session_error("parse MEMBER OF decimal target", error)
                                })?,
                            ast::ValueDatum::String(value) => {
                                serde_json::Value::String(value.clone())
                            }
                            ast::ValueDatum::Bytes(value)
                            | ast::ValueDatum::BitLiteral(value)
                            | ast::ValueDatum::HexLiteral(value) => serde_json::Value::String(
                                String::from_utf8_lossy(value).into_owned(),
                            ),
                        },
                        _ => serde_json::from_str(&target_text)
                            .unwrap_or_else(|_| serde_json::Value::String(target_text)),
                    };
                    let document: serde_json::Value = serde_json::from_str(&document_text)
                        .map_err(|error| session_error("parse MEMBER OF JSON document", error))?;
                    let target = astersql_types::json_functions::CreateBinaryJSON(target)
                        .map_err(|error| SessionError::new(error.to_string()))?;
                    let document_binary =
                        astersql_types::json_functions::CreateBinaryJSON(document.clone())
                            .map_err(|error| SessionError::new(error.to_string()))?;
                    let is_member = match document {
                        serde_json::Value::Array(values) => values.into_iter().any(|value| {
                            astersql_types::json_functions::CreateBinaryJSON(value).is_ok_and(
                                |candidate| {
                                    astersql_types::json_functions::CompareBinaryJSON(
                                        &candidate, &target,
                                    ) == 0
                                },
                            )
                        }),
                        _ => {
                            astersql_types::json_functions::CompareBinaryJSON(
                                &document_binary,
                                &target,
                            ) == 0
                        }
                    };
                    Ok(Some(u8::from(is_member).to_string()))
                }
                "json_contains" if matches!(Args.len(), 2 | 3) => {
                    let Some(document) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(target) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let document =
                        astersql_expression::builtin_json::ParseBinaryJSONFromString(&document)
                            .map_err(|error| {
                                session_error("parse JSON_CONTAINS document", error)
                            })?;
                    let target =
                        astersql_expression::builtin_json::ParseBinaryJSONFromString(&target)
                            .map_err(|error| session_error("parse JSON_CONTAINS target", error))?;
                    let path = if Args.len() == 3 {
                        let Some(path) = relational_expression_value(&Args[2], row)? else {
                            return Ok(None);
                        };
                        Some(path)
                    } else {
                        None
                    };
                    astersql_expression::builtin_json::json_contains(
                        &document,
                        &target,
                        path.as_deref(),
                    )
                    .map_err(|error| SessionError::new(error.to_string()))
                    .map(|result| result.map(|value| u8::from(value).to_string()))
                }
                "json_overlaps" if Args.len() == 2 => {
                    let Some(left) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(right) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let left = astersql_expression::builtin_json::ParseBinaryJSONFromString(&left)
                        .map_err(|error| {
                            session_error("parse JSON_OVERLAPS left argument", error)
                        })?;
                    let right =
                        astersql_expression::builtin_json::ParseBinaryJSONFromString(&right)
                            .map_err(|error| {
                                session_error("parse JSON_OVERLAPS right argument", error)
                            })?;
                    Ok(Some(
                        u8::from(astersql_expression::builtin_json::json_overlaps(
                            &left, &right,
                        ))
                        .to_string(),
                    ))
                }
                "char_length" | "character_length" if Args.len() == 1 => {
                    Ok(relational_expression_value(&Args[0], row)?
                        .map(|value| value.chars().count().to_string()))
                }
                "space" if Args.len() == 1 => {
                    let Some(length) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let length = length
                        .parse::<usize>()
                        .map_err(|error| session_error("parse SPACE length", error))?;
                    Ok(Some(" ".repeat(length)))
                }
                "strcmp" if Args.len() == 2 => {
                    let left = relational_expression_value(&Args[0], row)?;
                    let right = relational_expression_value(&Args[1], row)?;
                    Ok(left
                        .as_deref()
                        .zip(right.as_deref())
                        .map(|(left, right)| match left.cmp(right) {
                            std::cmp::Ordering::Less => "-1",
                            std::cmp::Ordering::Equal => "0",
                            std::cmp::Ordering::Greater => "1",
                        })
                        .map(str::to_owned))
                }
                "abs" if Args.len() == 1 => Ok(relational_numeric_value(&Args[0], row)?
                    .map(|value| {
                        value
                            .checked_abs()
                            .ok_or_else(|| SessionError::new("BIGINT value is out of range"))
                            .map(|value| value.to_string())
                    })
                    .transpose()?),
                "round" if matches!(Args.len(), 1 | 2) => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let value = value
                        .parse::<f64>()
                        .map_err(|error| session_error("parse ROUND argument", error))?;
                    let digits = if Args.len() == 2 {
                        let Some(digits) = relational_expression_value(&Args[1], row)? else {
                            return Ok(None);
                        };
                        digits
                            .parse::<i32>()
                            .map_err(|error| session_error("parse ROUND precision", error))?
                    } else {
                        0
                    };
                    let scale = 10_f64.powi(digits);
                    let rounded = if digits >= 0 {
                        (value * scale).round() / scale
                    } else {
                        (value / scale.recip()).round() * scale.recip()
                    };
                    Ok(Some(rounded.to_string()))
                }
                "truncate" if Args.len() == 2 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(digits) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let value = value
                        .parse::<f64>()
                        .map_err(|error| session_error("parse TRUNCATE argument", error))?;
                    let digits = digits
                        .parse::<i32>()
                        .map_err(|error| session_error("parse TRUNCATE precision", error))?;
                    let scale = 10_f64.powi(digits);
                    let truncated = if digits >= 0 {
                        (value * scale).trunc() / scale
                    } else {
                        (value / scale.recip()).trunc() * scale.recip()
                    };
                    Ok(Some(truncated.to_string()))
                }
                "atan2" if Args.len() == 2 => {
                    let Some(left) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(right) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let left = left
                        .parse::<f64>()
                        .map_err(|error| session_error("parse ATAN2 left argument", error))?;
                    let mut right = right
                        .parse::<f64>()
                        .map_err(|error| session_error("parse ATAN2 right argument", error))?;
                    if right == 0.0
                        && matches!(
                            Args[1].Kind,
                            ast::ExprKind::Unary { ref Op, .. } if Op == "-"
                        )
                    {
                        right = -0.0;
                    }
                    Ok(relational_float_string(left.atan2(right)))
                }
                "mid" | "substr" | "substring" if (2..=3).contains(&Args.len()) => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(start) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let start = start
                        .parse::<i64>()
                        .map_err(|_| SessionError::new("substring start must be an integer"))?;
                    let binary = super::row_codec::binary_runtime_bytes(&value);
                    let chars = binary.as_ref().map_or_else(
                        || value.chars().collect::<Vec<_>>(),
                        |bytes| bytes.iter().map(|byte| char::from(*byte)).collect(),
                    );
                    let offset = if start > 0 {
                        usize::try_from(start - 1).unwrap_or(usize::MAX)
                    } else if start < 0 {
                        let distance = usize::try_from(start.unsigned_abs()).unwrap_or(usize::MAX);
                        let Some(offset) = chars.len().checked_sub(distance) else {
                            return Ok(Some(String::new()));
                        };
                        offset
                    } else {
                        return Ok(Some(String::new()));
                    };
                    let length = if Args.len() == 3 {
                        let length = relational_expression_value(&Args[2], row)?
                            .and_then(|length| length.parse::<i64>().ok())
                            .ok_or_else(|| {
                                SessionError::new("substring length must be an integer")
                            })?;
                        if length <= 0 {
                            return Ok(Some(String::new()));
                        }
                        usize::try_from(length).unwrap_or(usize::MAX)
                    } else {
                        chars.len().saturating_sub(offset)
                    };
                    if binary.is_some() {
                        return Ok(Some(format!(
                            "{}{}",
                            super::row_codec::BINARY_RUNTIME_PREFIX,
                            chars
                                .into_iter()
                                .skip(offset)
                                .take(length)
                                .map(|byte| format!("{:02X}", byte as u8))
                                .collect::<String>()
                        )));
                    }
                    Ok(Some(
                        chars
                            .into_iter()
                            .skip(offset)
                            .take(length)
                            .collect::<String>(),
                    ))
                }
                "isnull" if Args.len() == 1 => Ok(Some(
                    u8::from(relational_expression_value(&Args[0], row)?.is_none()).to_string(),
                )),
                "find_in_set" if Args.len() == 2 => {
                    let Some(needle) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(list) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    if needle.contains(',') {
                        return Ok(Some("0".to_owned()));
                    }
                    Ok(Some(
                        list.split(',')
                            .position(|candidate| candidate == needle)
                            .map_or(0, |index| index + 1)
                            .to_string(),
                    ))
                }
                "space" if Args.len() == 1 => {
                    let Some(count) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let count = count
                        .parse::<i64>()
                        .map_err(|error| session_error("parse SPACE count", error))?;
                    Ok(Some(" ".repeat(count.max(0) as usize)))
                }
                "vec_from_text" if Args.len() == 1 => relational_expression_value(&Args[0], row)?
                    .map(|value| {
                        astersql_types::vector::ParseVectorFloat32(&value)
                            .map(|vector| vector.String())
                            .map_err(|error| session_error("parse VEC_FROM_TEXT argument", error))
                    })
                    .transpose(),
                "vec_dims" if Args.len() == 1 => relational_expression_value(&Args[0], row)?
                    .map(|value| {
                        astersql_types::vector::ParseVectorFloat32(&value)
                            .map(|vector| vector.Len().to_string())
                            .map_err(|error| session_error("parse VEC_DIMS argument", error))
                    })
                    .transpose(),
                "vec_l1_distance"
                | "vec_l2_distance"
                | "vec_negative_inner_product"
                | "vec_cosine_distance"
                    if Args.len() == 2 =>
                {
                    let Some(left) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let Some(right) = relational_expression_value(&Args[1], row)? else {
                        return Ok(None);
                    };
                    let left = astersql_types::vector::ParseVectorFloat32(&left)
                        .map_err(|error| session_error("parse left vector argument", error))?;
                    let right = astersql_types::vector::ParseVectorFloat32(&right)
                        .map_err(|error| session_error("parse right vector argument", error))?;
                    let result = match name.as_str() {
                        "vec_l1_distance" => left.L1Distance(&right),
                        "vec_l2_distance" => left.L2Distance(&right),
                        "vec_negative_inner_product" => left.NegativeInnerProduct(&right),
                        "vec_cosine_distance" => left.CosineDistance(&right),
                        _ => unreachable!("vector distance function checked above"),
                    };
                    result
                        .map(relational_float_string)
                        .map_err(|error| session_error("compute vector cosine distance", error))
                }
                "vec_l2_norm" if Args.len() == 1 => {
                    let Some(value) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let vector = astersql_types::vector::ParseVectorFloat32(&value)
                        .map_err(|error| session_error("parse VEC_L2_NORM argument", error))?;
                    Ok(relational_float_string(vector.L2Norm()))
                }
                "adddate" | "date_add" | "subdate" | "date_sub" if Args.len() == 3 => {
                    // The parser expands ADDDATE(date, days) to the same three
                    // arguments as DATE_ADD(date, INTERVAL days DAY). Reuse the
                    // canonical temporal factory for casts, calendar arithmetic,
                    // NULLs, and overflow instead of approximating elapsed days.
                    use astersql_expression::BuildContext;
                    let values = Args
                        .iter()
                        .map(|arg| match &arg.Kind {
                            ast::ExprKind::TimeUnit(unit) => {
                                Ok(Some(format!("{unit:?}").to_ascii_uppercase()))
                            }
                            _ => relational_expression_value(arg, row),
                        })
                        .collect::<SessionResult<Vec<_>>>()?;
                    if values.iter().any(Option::is_none) {
                        return Ok(None);
                    }
                    let values = values.into_iter().map(Option::unwrap).collect::<Vec<_>>();
                    let context = astersql_expression_exprstatic::NewExprContext(Vec::new());
                    let arguments = values
                        .iter()
                        .map(|value| {
                            Box::new(astersql_expression::NewStrConst(value))
                                as Box<dyn astersql_expression::Expression>
                        })
                        .collect();
                    let function = astersql_expression::NewFunctionBase(
                        &context,
                        &name,
                        *astersql_expression::types::NewFieldType(
                            astersql_expression::mysql::TypeUnspecified,
                        ),
                        arguments,
                    )
                    .map_err(|error| session_error("build date arithmetic", error))?;
                    let (mut value, null) = function
                        .EvalTime(
                            context.GetEvalCtx(),
                            astersql_expression::chunk::Row::default(),
                        )
                        .map_err(|error| session_error("evaluate date arithmetic", error))?;
                    if null {
                        return Ok(None);
                    }
                    if !values[0].contains(':')
                        && matches!(
                            values[2].to_ascii_uppercase().as_str(),
                            "DAY" | "WEEK" | "MONTH" | "QUARTER" | "YEAR"
                        )
                    {
                        value.SetType(astersql_expression::mysql::TypeDate);
                    }
                    Ok(Some(value.String()))
                }
                "sleep" if Args.len() == 1 => {
                    let Some(seconds) = relational_expression_value(&Args[0], row)? else {
                        return Ok(None);
                    };
                    let seconds = seconds
                        .parse::<f64>()
                        .map_err(|error| session_error("parse SLEEP duration", error))?;
                    if !seconds.is_finite() || seconds < 0.0 {
                        return Err(SessionError::new("SLEEP duration must be nonnegative"));
                    }
                    std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
                    Ok(Some("0".to_owned()))
                }
                _ if !astersql_expression::formal_registry::IsFunctionSupported(&name)
                    && PG_CAST_TABLE.with(|slot| slot.borrow().is_some()) =>
                {
                    let types = PG_CAST_TABLE.with(|slot| {
                        let table = slot.borrow();
                        let table = table.as_ref().expect("PostgreSQL scalar context");
                        Args.iter()
                            .map(|arg| {
                                super::query::pg_integer_literal_type(arg)
                                    .unwrap_or_else(|| relational_expression_type(arg, table))
                                    .GetType()
                            })
                            .collect::<Vec<_>>()
                    });
                    Err(super::function_diagnostics::no_matching_function(
                        expression, &types,
                    ))
                }
                _ => Err(SessionError::new(format!(
                    "unsupported scalar function {}",
                    FnName.O
                ))),
            }
        }
        _ => Err(SessionError::new(
            "unsupported relational scalar expression",
        )),
    }
}

// NULL placement is independent of direction; an absent policy retains MySQL defaults.
pub(super) fn relational_order_compare(
    left: Option<&str>,
    right: Option<&str>,
    desc: bool,
    nulls_first: Option<bool>,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let first = nulls_first.unwrap_or(!desc);
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => {
            if first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), None) => {
            if first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(a), Some(b)) => {
            let (a_bytes, b_bytes) = (binary_runtime_bytes(a), binary_runtime_bytes(b));
            let order = if a_bytes.is_some() || b_bytes.is_some() {
                a_bytes
                    .as_deref()
                    .unwrap_or(a.as_bytes())
                    .cmp(b_bytes.as_deref().unwrap_or(b.as_bytes()))
            } else {
                relational_compare(a, b)
            };
            if desc { order.reverse() } else { order }
        }
    }
}

/// 按 ORDER BY 对关系行排序。
pub(super) fn sort_relational_rows(
    rows: &mut [RelationalRow],
    order_by: &[ast::ByItem],
) -> SessionResult<()> {
    sort_relational_rows_impl(rows, order_by, None)
}

/// 按 ORDER BY 与目标表列声明排序，确保字符串列遵循已持久化的 collation。
pub(super) fn sort_relational_rows_for_table(
    rows: &mut [RelationalRow],
    order_by: &[ast::ByItem],
    table: &astersql_meta_model::TableInfo,
) -> SessionResult<()> {
    sort_relational_rows_impl(rows, order_by, Some(table))
}

fn sort_relational_rows_impl(
    rows: &mut [RelationalRow],
    order_by: &[ast::ByItem],
    table: Option<&astersql_meta_model::TableInfo>,
) -> SessionResult<()> {
    let expressions = order_by
        .iter()
        .map(|item| {
            let string_column = table
                .and_then(|table| relational_expression_column(&item.Expr, table))
                .filter(|column| astersql_types::field::IsString(column.GetType()));
            (item.Expr.clone(), item.Desc, item.NullsFirst, string_column)
        })
        .collect::<Vec<_>>();
    let mut decorated = rows
        .iter()
        .cloned()
        .map(|row| {
            let keys = expressions
                .iter()
                .map(|(expression, _, _, _)| relational_expression_value(expression, &row.1))
                .collect::<SessionResult<Vec<_>>>()?;
            Ok((row, keys))
        })
        .collect::<SessionResult<Vec<_>>>()?;
    decorated.sort_by(|left, right| {
        for (index, (_, desc, nulls_first, string_column)) in expressions.iter().enumerate() {
            let left_value = left.1[index].as_deref();
            let right_value = right.1[index].as_deref();
            let ordering = if let Some(column) = string_column {
                let first = nulls_first.unwrap_or(!desc);
                match (left_value, right_value) {
                    (None, None) => std::cmp::Ordering::Equal,
                    (None, Some(_)) => {
                        if first {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Greater
                        }
                    }
                    (Some(_), None) => {
                        if first {
                            std::cmp::Ordering::Greater
                        } else {
                            std::cmp::Ordering::Less
                        }
                    }
                    (Some(a), Some(b)) => {
                        let (a_bytes, b_bytes) =
                            (binary_runtime_bytes(a), binary_runtime_bytes(b));
                        let order = if a_bytes.is_some() || b_bytes.is_some() {
                            a_bytes
                                .as_deref()
                                .unwrap_or(a.as_bytes())
                                .cmp(b_bytes.as_deref().unwrap_or(b.as_bytes()))
                        } else {
                            astersql_util_collate::GetCollator(column.GetCollate())
                                .Compare(a, b)
                                .cmp(&0)
                        };
                        if *desc { order.reverse() } else { order }
                    }
                }
            } else {
                relational_order_compare(left_value, right_value, *desc, *nulls_first)
            };
            if !ordering.is_eq() {
                return ordering;
            }
        }
        std::cmp::Ordering::Equal
    });
    for (output, (row, _)) in rows.iter_mut().zip(decorated) {
        *output = row;
    }
    Ok(())
}

fn select_projection_expressions(
    fields: &ast::FieldList,
    wildcard_columns: &[String],
) -> Vec<ast::ExprNode> {
    let mut expressions = Vec::new();
    for field in &fields.Fields {
        if field.WildCard.is_some() {
            expressions.extend(wildcard_columns.iter().map(|column| ast::ExprNode {
                node_text: Default::default(),
                Kind: ast::ExprKind::Column(ast::ColumnName {
                    Schema: ast::CIStr::default(),
                    Table: ast::CIStr::default(),
                    Name: ast::NewCIStr(column),
                    PostgreSQLParts: Vec::new(),
                }),
                OriginTextPosition: 0,
                Flag: Default::default(),
            }));
        } else if let Some(expression) = field.Expr.as_ref() {
            expressions.push(expression.clone());
        }
    }
    expressions
}

fn positional_index(value: &ast::ValueExpr) -> Option<usize> {
    match &value.Datum {
        ast::ValueDatum::Int64(_) | ast::ValueDatum::Uint64(_) => {
            value.text().parse::<usize>().ok()
        }
        _ => None,
    }
}

fn aggregate_label(expression: &ast::ExprNode) -> Option<String> {
    let ast::ExprKind::AggregateFunction { Name, Args, .. } = &expression.Kind else {
        return None;
    };
    let argument = Args.first().map_or("?", |argument| match &argument.Kind {
        ast::ExprKind::Column(column) => column.Name.L.as_str(),
        _ => "?",
    });
    Some(format!("{}({argument})", Name.to_ascii_lowercase()))
}

pub(super) fn resolve_select_order_by(
    order_by: &[ast::ByItem],
    fields: &ast::FieldList,
    wildcard_columns: &[String],
) -> SessionResult<Vec<ast::ByItem>> {
    let projections = select_projection_expressions(fields, wildcard_columns);
    order_by
        .iter()
        .map(|item| {
            let expression = match &item.Expr.Kind {
                ast::ExprKind::Column(column) => {
                    let aliased = fields.Fields.iter().find_map(|field| {
                        (field.AsName.L == column.Name.L)
                            .then(|| field.Expr.clone())
                            .flatten()
                    });
                    aliased.or_else(|| {
                        let mut matching = fields.Fields.iter().filter_map(|field| {
                            let expression = field.Expr.as_ref()?;
                            matches!(
                                &expression.Kind,
                                ast::ExprKind::Column(projected)
                                    if projected.Name.L == column.Name.L
                            )
                            .then(|| expression.clone())
                        });
                        let first = matching.next()?;
                        matching.next().is_none().then_some(first)
                    })
                }
                ast::ExprKind::Value(value) => {
                    let Some(position) = positional_index(value) else {
                        return Ok(item.clone());
                    };
                    let index = position.checked_sub(1).ok_or_else(|| {
                        SessionError::new("[planner:1054]Unknown column '?' in 'order clause'")
                    })?;
                    Some(projections.get(index).cloned().ok_or_else(|| {
                        SessionError::new("[planner:1054]Unknown column '?' in 'order clause'")
                    })?)
                }
                _ => None,
            };
            Ok(expression.map_or_else(
                || item.clone(),
                |expression| ast::ByItem {
                    Expr: expression,
                    Desc: item.Desc,
                    NullsFirst: item.NullsFirst,
                },
            ))
        })
        .collect()
}

pub(super) fn resolve_select_group_by(
    group_by: &[ast::ByItem],
    fields: &ast::FieldList,
    wildcard_columns: &[String],
) -> SessionResult<Vec<ast::ByItem>> {
    let projections = select_projection_expressions(fields, wildcard_columns);
    group_by
        .iter()
        .map(|item| {
            let ast::ExprKind::Value(value) = &item.Expr.Kind else {
                return Ok(item.clone());
            };
            let Some(position) = positional_index(value) else {
                return Ok(item.clone());
            };
            let expression = position
                .checked_sub(1)
                .and_then(|index| projections.get(index))
                .cloned()
                .ok_or_else(|| {
                    SessionError::new("[planner:1054]Unknown column '?' in 'group statement'")
                })?;
            if let Some(label) = aggregate_label(&expression) {
                return Err(SessionError::new(format!(
                    "[planner:1056]Can't group on '{label}'"
                )));
            }
            Ok(ast::ByItem {
                Expr: expression,
                Desc: item.Desc,
                NullsFirst: item.NullsFirst,
            })
        })
        .collect()
}

pub(super) fn expression_contains_function(expression: &ast::ExprNode, target: &str) -> bool {
    match &expression.Kind {
        ast::ExprKind::Function { FnName, Args, .. } => {
            FnName.L.eq_ignore_ascii_case(target)
                || Args
                    .iter()
                    .any(|argument| expression_contains_function(argument, target))
        }
        ast::ExprKind::Binary { L, R, .. } => {
            expression_contains_function(L, target) || expression_contains_function(R, target)
        }
        ast::ExprKind::Unary { V, .. }
        | ast::ExprKind::Parentheses(V)
        | ast::ExprKind::Cast { Expr: V, .. }
        | ast::ExprKind::Collate { Expr: V, .. } => expression_contains_function(V, target),
        _ => false,
    }
}

pub(super) fn expression_contains_cast(expression: &ast::ExprNode) -> bool {
    match &expression.Kind {
        ast::ExprKind::Cast { .. } => true,
        ast::ExprKind::Function { Args, .. } => Args.iter().any(expression_contains_cast),
        ast::ExprKind::Binary { L, R, .. } => {
            expression_contains_cast(L) || expression_contains_cast(R)
        }
        ast::ExprKind::Unary { V, .. }
        | ast::ExprKind::Parentheses(V)
        | ast::ExprKind::Collate { Expr: V, .. } => expression_contains_cast(V),
        _ => false,
    }
}

pub(super) fn binary_cast_literal_value(
    expression: &ast::ExprNode,
    target: &astersql_parser_types::types::FieldType,
) -> Option<String> {
    if target.GetCharset() != "binary"
        || !matches!(
            target.GetType(),
            astersql_parser_mysql::r#type::TypeString
                | astersql_parser_mysql::r#type::TypeVarString
        )
    {
        return None;
    }
    let ast::ExprKind::Value(value) = &expression.Kind else {
        return None;
    };
    let (ast::ValueDatum::HexLiteral(bytes) | ast::ValueDatum::Bytes(bytes)) = &value.Datum else {
        return None;
    };
    Some(format!(
        "__astersql_binary_hex__:{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// Native connection functions keep their descriptor before any row is produced.
pub(super) fn mysql_connection_function_type(
    name: &str,
) -> Option<astersql_parser_types::FieldType> {
    use astersql_parser_mysql::r#type::*;
    let mut tp = astersql_parser_types::NewFieldType(match name {
        "database" => TypeVarString,
        "connection_id" => TypeLonglong,
        _ => return None,
    });
    if name == "database" {
        tp.SetFlen(64);
        tp.SetCharset("utf8mb4".into());
        tp.SetCollate("utf8mb4_bin".into());
    } else {
        tp.SetFlen(21);
        tp.SetDecimal(0);
        tp.AddFlag(UnsignedFlag | NotNullFlag | BinaryFlag);
        tp.SetCharset("binary".into());
        tp.SetCollate("binary".into());
    }
    Some(tp)
}

pub(super) fn relational_expression_type(
    expression: &ast::ExprNode,
    table: &astersql_meta_model::TableInfo,
) -> astersql_parser_types::types::FieldType {
    let new_type = |tp| {
        let mut field_type = astersql_parser_types::NewFieldType(tp);
        if matches!(
            tp,
            astersql_parser_mysql::r#type::TypeString
                | astersql_parser_mysql::r#type::TypeVarchar
                | astersql_parser_mysql::r#type::TypeVarString
        ) {
            field_type.SetCharset("utf8mb4".to_owned());
            field_type.SetCollate("utf8mb4_bin".to_owned());
        } else {
            field_type.SetCharset("binary".to_owned());
            field_type.SetCollate("binary".to_owned());
            field_type.AddFlag(astersql_parser_mysql::r#type::BinaryFlag);
        }
        field_type
    };
    match &expression.Kind {
        ast::ExprKind::ExplicitRow { .. } | ast::ExprKind::ImplicitRow { .. } => {
            super::pg_record::record_type(expression, &HashMap::new())
                .map(super::pg_record::field_type)
                .unwrap_or_default()
        }
        ast::ExprKind::Array { .. } => super::pg_array::array_type(expression, &HashMap::new())
            .map(|element| super::pg_array::constructor_field_type(expression, element))
            .unwrap_or_default(),
        ast::ExprKind::Value(value) => value.Type.clone(),
        ast::ExprKind::Cast { Tp, .. }
            if matches!(
                Tp.GetType(),
                astersql_parser_mysql::r#type::TypeDate
                    | astersql_parser_mysql::r#type::TypeDuration
                    | astersql_parser_mysql::r#type::TypeDatetime
            ) || Tp.PostgreSQLArrayElement().is_some()
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgInt4Range
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgNumRange
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgJsonb
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgJson
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgUuid
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgInterval
                || Tp.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz
                || Tp.PostgreSQLTextOid().is_some()
                || (Tp.GetCharset() == "binary"
                    && matches!(
                        Tp.GetType(),
                        astersql_parser_mysql::r#type::TypeString
                            | astersql_parser_mysql::r#type::TypeVarString
                            | astersql_parser_mysql::r#type::TypeBlob
                    ))
                || Tp.GetFlag() & astersql_parser_mysql::r#type::IsBooleanFlag != 0 =>
        {
            Tp.clone()
        }
        ast::ExprKind::Cast {
            Tp,
            FunctionType:
                ast::CastFunctionType::PostgreSQLInt2
                | ast::CastFunctionType::PostgreSQLInt4
                | ast::CastFunctionType::PostgreSQLInt8
                | ast::CastFunctionType::PostgreSQLNumeric
                | ast::CastFunctionType::PostgreSQLFloat4
                | ast::CastFunctionType::PostgreSQLFloat8,
            ..
        } => Tp.clone(),
        ast::ExprKind::Column(column) => table
            .Columns
            .iter()
            .find(|candidate| candidate.Name.L == column.Name.L)
            .map(|column| column.FieldType.clone())
            .unwrap_or_else(|| new_type(astersql_parser_mysql::r#type::TypeVarString)),
        ast::ExprKind::Parentheses(inner) | ast::ExprKind::Collate { Expr: inner, .. } => {
            relational_expression_type(inner, table)
        }
        ast::ExprKind::Unary { Op, V } if Op == "+" || Op == "-" => {
            relational_expression_type(V, table)
        }
        ast::ExprKind::Unary { Op, .. } if Op.eq_ignore_ascii_case("not") || Op == "!" => {
            new_type(astersql_parser_mysql::r#type::TypeLonglong)
        }
        ast::ExprKind::Binary { Op, .. }
            if matches!(Op.as_str(), "is distinct from" | "is not distinct from") =>
        {
            let mut tp = new_type(astersql_parser_mysql::r#type::TypeTiny);
            tp.AddFlag(
                astersql_parser_mysql::r#type::IsBooleanFlag
                    | astersql_parser_mysql::r#type::NotNullFlag,
            );
            tp
        }
        ast::ExprKind::Binary { Op, .. }
            if matches!(
                Op.to_ascii_lowercase().as_str(),
                "=" | "==" | "!=" | "<>" | "<=>" | ">" | ">=" | "<" | "<=" | "and" | "or"
            ) =>
        {
            new_type(astersql_parser_mysql::r#type::TypeLonglong)
        }
        ast::ExprKind::Binary { Op, L, R }
            if matches!(Op.as_str(), "+" | "-" | "*")
                && PG_CAST_TABLE.with(|slot| slot.borrow().is_some())
                && [L.as_ref(), R.as_ref()].iter().all(|arg| {
                    super::query::pg_integer_literal_type(arg)
                        .unwrap_or_else(|| relational_expression_type(arg, table))
                        .GetType()
                        == astersql_parser_mysql::r#type::TypeLong
                }) =>
        {
            new_type(astersql_parser_mysql::r#type::TypeLong)
        }
        ast::ExprKind::Binary { Op, .. } if Op == "||" => {
            let mut tp = new_type(astersql_parser_mysql::r#type::TypeVarString);
            tp.SetPostgreSQLTextOid(25);
            tp
        }
        ast::ExprKind::Binary { Op, .. } if Op == "/" => {
            new_type(astersql_parser_mysql::r#type::TypeNewDecimal)
        }
        ast::ExprKind::Binary { .. }
        | ast::ExprKind::IsNull { .. }
        | ast::ExprKind::IsTruth { .. }
        | ast::ExprKind::InList { .. }
        | ast::ExprKind::Between { .. }
        | ast::ExprKind::Like { .. } => new_type(astersql_parser_mysql::r#type::TypeLonglong),
        ast::ExprKind::Function {
            FnName,
            Schema,
            Args,
        } if FnName.L == "version"
            && Args.is_empty()
            && (Schema.L.is_empty() || Schema.L == "pg_catalog") =>
        {
            new_type(astersql_parser_mysql::r#type::TypeVarString)
        }
        ast::ExprKind::Function {
            FnName,
            Schema,
            Args,
        } if FnName.L == "pg_backend_pid"
            && Args.is_empty()
            && (Schema.L.is_empty() || Schema.L == "pg_catalog") =>
        {
            new_type(astersql_parser_mysql::r#type::TypeLong)
        }
        ast::ExprKind::Function {
            FnName,
            Schema,
            Args,
        } if FnName.L == "pg_typeof"
            && Args.len() == 1
            && (Schema.L.is_empty() || Schema.L == "pg_catalog") =>
        {
            new_type(astersql_parser_mysql::r#type::TypePgRegtype)
        }
        ast::ExprKind::Function {
            FnName,
            Schema,
            Args,
        } if matches!(FnName.L.as_str(), "current_database" | "current_schema")
            && Args.is_empty()
            && (Schema.L.is_empty() || Schema.L == "pg_catalog") =>
        {
            new_type(astersql_parser_mysql::r#type::TypePgName)
        }
        ast::ExprKind::Case {
            WhenClauses,
            ElseClause,
            ..
        } => {
            let mut types = WhenClauses
                .iter()
                .map(|clause| relational_expression_type(&clause.Result, table))
                .collect::<Vec<_>>();
            if let Some(else_clause) = ElseClause {
                types.push(relational_expression_type(else_clause, table));
            }
            let first_type = types
                .first()
                .map(|field_type| field_type.GetType())
                .unwrap_or(astersql_parser_mysql::r#type::TypeNull);
            if types
                .iter()
                .all(|field_type| field_type.GetType() == first_type)
            {
                types
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| new_type(astersql_parser_mysql::r#type::TypeNull))
            } else if types.iter().any(|field_type| {
                matches!(
                    field_type.GetType(),
                    astersql_parser_mysql::r#type::TypeString
                        | astersql_parser_mysql::r#type::TypeVarchar
                )
            }) {
                new_type(astersql_parser_mysql::r#type::TypeVarchar)
            } else if types.iter().any(|field_type| {
                field_type.GetType() == astersql_parser_mysql::r#type::TypeVarString
            }) {
                new_type(astersql_parser_mysql::r#type::TypeVarString)
            } else {
                new_type(astersql_parser_mysql::r#type::TypeLonglong)
            }
        }
        ast::ExprKind::Function {
            FnName,
            Schema,
            Args,
        } if matches!(FnName.L.as_str(), "lower" | "upper" | "isempty")
            && (Schema.L.is_empty() || Schema.L == "pg_catalog")
            && Args.len() == 1
            && matches!(
                relational_expression_type(&Args[0], table).GetType(),
                astersql_parser_mysql::r#type::TypePgInt4Range
                    | astersql_parser_mysql::r#type::TypePgNumRange
            ) =>
        {
            let inputs = vec![relational_expression_type(&Args[0], table)];
            let mut result = new_type(
                astersql_expression::formal_registry::resolve_pg_typed_signature(
                    &FnName.L, &inputs,
                )
                .expect("range bound signature")
                .result,
            );
            if FnName.L == "isempty" {
                result.AddFlag(astersql_parser_mysql::r#type::IsBooleanFlag);
            }
            result
        }
        ast::ExprKind::Function {
            FnName,
            Schema,
            Args,
        } if matches!(
            FnName.L.as_str(),
            "array_length" | "cardinality" | "array_append" | "int4range" | "numrange"
        ) && (Schema.L.is_empty() || Schema.L == "pg_catalog")
            && astersql_expression::formal_registry::resolve_pg_typed_signature(
                &FnName.L,
                &Args
                    .iter()
                    .map(|arg| relational_expression_type(arg, table))
                    .collect::<Vec<_>>(),
            )
            .is_ok() =>
        {
            let mut result = new_type(if FnName.L == "int4range" {
                astersql_parser_mysql::r#type::TypePgInt4Range
            } else if FnName.L == "numrange" {
                astersql_parser_mysql::r#type::TypePgNumRange
            } else if FnName.L == "array_append" {
                astersql_parser_mysql::r#type::TypeVarString
            } else {
                astersql_parser_mysql::r#type::TypeLong
            });
            if FnName.L == "array_append" {
                result.SetPostgreSQLArrayElement(
                    astersql_expression::formal_registry::pg_array_append_element(
                        &Args
                            .iter()
                            .map(|arg| relational_expression_type(arg, table))
                            .collect::<Vec<_>>(),
                    )
                    .expect("validated array append signature"),
                );
            }
            result
        }
        ast::ExprKind::Function { FnName, Args, .. } => match FnName.L.as_str() {
            "database" | "connection_id" if Args.is_empty() => {
                mysql_connection_function_type(&FnName.L).unwrap()
            }
            "coalesce" | "ifnull" | "nullif" => Args
                .iter()
                .map(|argument| relational_expression_type(argument, table))
                .find(|field_type| field_type.GetType() != astersql_parser_mysql::r#type::TypeNull)
                .unwrap_or_else(|| new_type(astersql_parser_mysql::r#type::TypeNull)),
            "upper" | "ucase" | "lower" | "lcase" | "concat" | "lpad" => {
                new_type(astersql_parser_mysql::r#type::TypeVarString)
            }
            "abs" | "length" | "octet_length" | "char_length" | "character_length" => {
                new_type(astersql_parser_mysql::r#type::TypeLonglong)
            }
            _ => new_type(astersql_parser_mysql::r#type::TypeVarString),
        },
        ast::ExprKind::WindowFunction { Name, .. }
            if matches!(
                Name.to_ascii_lowercase().as_str(),
                "min_count" | "max_count" | "row_number" | "rank"
            ) =>
        {
            new_type(astersql_parser_mysql::r#type::TypeLonglong)
        }
        ast::ExprKind::WindowFunction { Name, Args, .. }
            if Name.eq_ignore_ascii_case("last_value")
                || (matches!(Name.to_ascii_lowercase().as_str(), "lag" | "lead")
                    && PG_CAST_TABLE.with(|slot| slot.borrow().is_some())) =>
        {
            let mut result = Args
                .first()
                .map(|argument| relational_expression_type(argument, table))
                .unwrap_or_else(|| new_type(astersql_parser_mysql::r#type::TypeVarString));
            if matches!(Name.to_ascii_lowercase().as_str(), "lag" | "lead")
                && let Some(default) = Args.get(2)
            {
                result = super::query::pg_union_common_type(
                    &result,
                    &relational_expression_type(default, table),
                )
                .unwrap_or(result);
            }
            result.DelFlag(astersql_parser_mysql::r#type::NotNullFlag);
            result
        }
        ast::ExprKind::AggregateFunction {
            Name, Args, Order, ..
        } => match Name.to_ascii_lowercase().as_str() {
            "percentile_cont" => new_type(astersql_parser_mysql::r#type::TypeDouble),
            "percentile_disc" => Order
                .first()
                .map(|item| relational_expression_type(&item.Expr, table))
                .unwrap_or_else(|| new_type(astersql_parser_mysql::r#type::TypeLong)),
            "count" | "min_count" | "max_count" | "bit_xor" => {
                new_type(astersql_parser_mysql::r#type::TypeLonglong)
            }
            "sum" | "avg" => new_type(astersql_parser_mysql::r#type::TypeNewDecimal),
            "min" | "max" => Args
                .first()
                .map(|argument| relational_expression_type(argument, table))
                .unwrap_or_else(|| new_type(astersql_parser_mysql::r#type::TypeVarString)),
            _ => new_type(astersql_parser_mysql::r#type::TypeVarString),
        },
        _ => new_type(astersql_parser_mysql::r#type::TypeVarString),
    }
}

// Capture identity while the bound physical table and column are available.
// Do not recover it later from an output label or table alias.
pub(super) fn relational_column_origin(
    table: &astersql_meta_model::TableInfo,
    column: &astersql_meta_model::ColumnInfo,
) -> Option<ConcreteColumnOrigin> {
    if table.ID <= 0
        || (table.View.is_some() && table.PostgreSQLView.is_none())
        || table.Sequence.is_some()
        || column.ID <= 0
        || column.Hidden
        || column.State != astersql_meta_model::StatePublic
    {
        return None;
    }
    let attribute_number = column
        .Offset
        .checked_add(1)
        .filter(|number| *number > 0)
        .and_then(|number| i16::try_from(number).ok())?;
    Some(ConcreteColumnOrigin {
        table_id: table.ID,
        attribute_number,
    })
}

pub(super) fn relational_expression_result_field(
    header: &str,
    expression: &ast::ExprNode,
    table: &astersql_meta_model::TableInfo,
) -> ConcreteResultField {
    ConcreteResultField {
        column: astersql_meta_model::ColumnInfo {
            Name: ast::NewCIStr(""),
            FieldType: relational_expression_type(expression, table),
            ..Default::default()
        },
        column_as_name: ast::NewCIStr(header),
        table_name: ast::CIStr::default(),
        table_as_name: ast::CIStr::default(),
        db_name: ast::CIStr::default(),
        column_origin: None,
    }
}

pub(crate) fn relational_window_value<F>(
    expression: &ast::ExprNode,
    rows: &[RelationalRow],
    row_index: usize,
    named_specs: &[ast::WindowSpec],
    evaluate: F,
) -> SessionResult<Option<String>>
where
    F: Fn(&ast::ExprNode, &HashMap<String, Option<String>>) -> SessionResult<Option<String>>,
{
    let ast::ExprKind::WindowFunction {
        Name, Args, Spec, ..
    } = &expression.Kind
    else {
        return Err(SessionError::new("expected a window expression"));
    };
    let spec = if !Spec.Name.L.is_empty() {
        named_specs
            .iter()
            .find(|candidate| candidate.Name.L == Spec.Name.L)
            .unwrap_or(Spec)
    } else if !Spec.Ref.L.is_empty() {
        named_specs
            .iter()
            .find(|candidate| candidate.Name.L == Spec.Ref.L)
            .unwrap_or(Spec)
    } else {
        Spec
    };
    let partition_key = |index: usize| -> SessionResult<Vec<Option<String>>> {
        spec.PartitionBy
            .iter()
            .map(|item| evaluate(&item.Expr, &rows[index].1))
            .collect()
    };
    let current_partition = partition_key(row_index)?;
    let mut partition = (0..rows.len())
        .map(|index| partition_key(index).map(|key| (key == current_partition).then_some(index)))
        .collect::<SessionResult<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    // Evaluate keys before sorting so expression failures propagate normally.
    let keys = partition
        .iter()
        .map(|index| {
            spec.OrderBy
                .iter()
                .map(|item| evaluate(&item.Expr, &rows[*index].1))
                .collect::<SessionResult<Vec<_>>>()
        })
        .collect::<SessionResult<Vec<_>>>()?;
    let numeric_range = Name.eq_ignore_ascii_case("last_value")
        && spec.Frame.as_ref().is_some_and(|f| {
            f.Type == ast::FrameType::Ranges
                && (f.Extent.Start.Expr.is_some() || f.Extent.End.Expr.is_some())
        });
    if numeric_range && spec.OrderBy.len() != 1 {
        return Err(SessionError::new(
            "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column",
        ));
    }
    if numeric_range
        && !PG_CAST_TABLE.with(|slot| {
            slot.borrow().as_ref().is_some_and(|table| {
                use astersql_parser_mysql::r#type::*;
                matches!(
                    relational_expression_type(&spec.OrderBy[0].Expr, table).GetType(),
                    TypeTiny
                        | TypeShort
                        | TypeLong
                        | TypeLonglong
                        | TypeInt24
                        | TypeNewDecimal
                        | TypeFloat
                        | TypeDouble
                )
            })
        })
    {
        return Err(SessionError::new(
            "numeric RANGE requires a numeric ORDER BY key",
        ));
    }
    let mut keyed = partition.into_iter().zip(keys).collect::<Vec<_>>();
    keyed.sort_by(|left, right| {
        for (i, item) in spec.OrderBy.iter().enumerate() {
            let numeric_cmp = if numeric_range {
                left.1[i]
                    .as_ref()
                    .zip(right.1[i].as_ref())
                    .and_then(|(a, b)| {
                        let a = a.parse::<astersql_types::pg_numeric::PgNumeric>().ok()?;
                        let b = b.parse::<astersql_types::pg_numeric::PgNumeric>().ok()?;
                        let cmp = a.compare(&b);
                        Some(if item.Desc { cmp.reverse() } else { cmp })
                    })
            } else {
                None
            };
            let cmp = numeric_cmp.unwrap_or_else(|| {
                relational_order_compare(
                    left.1[i].as_deref(),
                    right.1[i].as_deref(),
                    item.Desc,
                    if numeric_range {
                        item.NullsFirst.or(Some(item.Desc))
                    } else {
                        item.NullsFirst
                    },
                )
            });
            if !cmp.is_eq() {
                return cmp;
            }
        }
        std::cmp::Ordering::Equal
    });
    partition = keyed.iter().map(|(index, _)| *index).collect();
    let position = partition
        .iter()
        .position(|index| *index == row_index)
        .expect("current row belongs to its partition");
    if matches!(Name.to_ascii_lowercase().as_str(), "lag" | "lead")
        && PG_CAST_TABLE.with(|slot| slot.borrow().is_some())
    {
        use astersql_executor::windows;
        if !(1..=3).contains(&Args.len()) {
            return Err(SessionError::new(
                "LAG/LEAD requires one to three arguments",
            ));
        }
        fn int4_argument(arg: &ast::ExprNode, table: &astersql_meta_model::TableInfo) -> bool {
            use astersql_parser_mysql::r#type::*;
            let tp = relational_expression_type(arg, table);
            if tp.GetFlag() & IsBooleanFlag != 0 {
                return false;
            }
            match &arg.Kind {
                ast::ExprKind::Parentheses(inner) | ast::ExprKind::Unary { V: inner, .. } => {
                    int4_argument(inner, table)
                }
                ast::ExprKind::Binary { Op, L, R }
                    if matches!(Op.as_str(), "+" | "-" | "*" | "%") =>
                {
                    int4_argument(L, table) && int4_argument(R, table)
                }
                ast::ExprKind::Value(v) => matches!(
                    v.Datum,
                    ast::ValueDatum::Null
                        | ast::ValueDatum::Int64(_)
                        | ast::ValueDatum::Uint64(_)
                        | ast::ValueDatum::String(_)
                ),
                ast::ExprKind::ParamMarker { .. } => true,
                _ => matches!(
                    tp.GetType(),
                    TypeNull | TypeTiny | TypeShort | TypeLong | TypeInt24
                ),
            }
        }
        let valid = PG_CAST_TABLE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_none_or(|table| Args.iter().all(|arg| int4_argument(arg, table)))
        });
        if !valid {
            return Err(SessionError::with_source(
                "LAG/LEAD requires int4-compatible arguments",
                astersql_errors::SharedError::new(super::pg_array::PgArrayError {
                    state: "42883",
                    message: "LAG/LEAD requires int4-compatible arguments".into(),
                    position: None,
                }),
            ));
        }
        let integer = |expr: &ast::ExprNode, index: usize| -> SessionResult<windows::Value> {
            evaluate(expr, &rows[index].1)?
                .map(|v| {
                    let n = v.parse::<i64>().map_err(|_| {
                        SessionError::new("LAG/LEAD argument is not an integer value")
                    })?;
                    if i32::try_from(n).is_err() {
                        return Err(SessionError::with_source(
                            "LAG/LEAD integer out of range",
                            astersql_errors::SharedError::new(super::pg_array::PgArrayError {
                                state: "22003",
                                message: "integer out of range".into(),
                                position: None,
                            }),
                        ));
                    }
                    Ok(windows::Value::Int(n))
                })
                .transpose()
                .map(|v| v.unwrap_or(windows::Value::Null))
        };
        let lead = Name.eq_ignore_ascii_case("lead");
        let offsets = partition
            .iter()
            .map(|index| {
                Args.get(1)
                    .map(|e| integer(e, *index))
                    .transpose()
                    .map(|n| n.unwrap_or(windows::Value::Int(1)))
            })
            .collect::<SessionResult<Vec<_>>>()?;
        let targets = offsets
            .iter()
            .enumerate()
            .map(|(i, offset)| match offset {
                windows::Value::Int(n) => {
                    let source = i as i128 + if lead { *n as i128 } else { -(*n as i128) };
                    (source >= 0 && source < partition.len() as i128).then_some(source as usize)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut needed = vec![false; partition.len()];
        for target in targets.iter().flatten() {
            needed[*target] = true;
        }
        let mut input = Vec::with_capacity(partition.len());
        for (i, index) in partition.iter().enumerate() {
            let offset = offsets[i].clone();
            let out_of_bounds = matches!(offset, windows::Value::Int(_)) && targets[i].is_none();
            // Defaults belong to the current row and are needed only outside
            // the partition. A present NULL target never selects the default.
            let default = if out_of_bounds {
                Args.get(2)
                    .map(|e| integer(e, *index))
                    .transpose()?
                    .unwrap_or(windows::Value::Null)
            } else {
                windows::Value::Null
            };
            // NULL offsets and unreferenced values do not force evaluation of
            // a value expression that no row actually accesses.
            let value = if needed[i] {
                integer(&Args[0], *index)?
            } else {
                windows::Value::Null
            };
            input.push(vec![value, offset, default]);
        }
        let plan = windows::PhysicalWindowPlan {
            schema_columns: 4,
            partition_by: vec![],
            order_by: vec![],
            frame: None,
            window_functions: vec![Box::new(windows::Lag::with_row_arguments(0, 1, 2, lead))],
            pipelined_enabled: false,
        };
        let mut executor = windows::build(
            plan,
            Box::new(windows::VecChunkExecutor::new(vec![windows::Chunk::new(
                input,
            )])),
            false,
        )
        .map_err(|e| SessionError::new(e.to_string()))?;
        let context = windows::ExecContext::default();
        let result = (|| {
            executor
                .open(&context)
                .map_err(|e| SessionError::new(e.to_string()))?;
            let mut output = windows::Chunk::default();
            let mut seen = 0;
            loop {
                executor
                    .next(&context, &mut output)
                    .map_err(|e| SessionError::new(e.to_string()))?;
                if output.rows.is_empty() {
                    return Err(SessionError::new("missing LAG/LEAD result"));
                }
                if position < seen + output.rows.len() {
                    return match output.rows[position - seen].last() {
                        Some(windows::Value::Int(n)) => Ok(Some(n.to_string())),
                        Some(windows::Value::Null) => Ok(None),
                        _ => Err(SessionError::new("invalid LAG/LEAD result")),
                    };
                }
                seen += output.rows.len();
            }
        })();
        let closed = executor
            .close()
            .map_err(|e| SessionError::new(e.to_string()));
        return result.and_then(|v| closed.map(|_| v));
    }
    if Name.eq_ignore_ascii_case("last_value")
        && PG_CAST_TABLE.with(|slot| {
            slot.borrow().as_ref().is_some_and(|table| {
                Args.first().is_some_and(|arg| {
                    relational_expression_type(arg, table).GetType()
                        == astersql_parser_mysql::r#type::TypeLong
                })
            })
        })
    {
        use astersql_executor::windows;
        let argument = Args
            .first()
            .ok_or_else(|| SessionError::new("last_value requires one argument"))?;
        if Args.len() != 1 {
            return Err(SessionError::new("last_value requires one argument"));
        }
        let bound = |b: &ast::FrameBound, starting: bool| -> SessionResult<windows::FrameBound> {
            let offset_error = |null: bool| {
                let diagnostic = super::function_diagnostics::PgFunctionError {
                    detail: None,
                    state: if null { "22004" } else { "22013" },
                    message: format!(
                        "frame {} offset must not be {}",
                        if starting { "starting" } else { "ending" },
                        if null { "null" } else { "negative" }
                    ),
                    hint: None,
                    position: None,
                };
                SessionError::with_source(
                    diagnostic.to_string(),
                    astersql_errors::SharedError::new(diagnostic),
                )
            };
            let kind = match b.Type {
                ast::BoundType::Preceding => windows::BoundType::Preceding,
                ast::BoundType::CurrentRow => windows::BoundType::CurrentRow,
                ast::BoundType::Following => windows::BoundType::Following,
            };
            if numeric_range && !b.UnBounded {
                if b.Unit != ast::TimeUnitType::Invalid {
                    return Err(SessionError::new(
                        "numeric RANGE requires a numeric ORDER BY key",
                    ));
                }
                let text = if b.Type == ast::BoundType::CurrentRow {
                    "0".to_string()
                } else {
                    b.Expr
                        .as_ref()
                        .map(|e| evaluate(e, &rows[row_index].1))
                        .transpose()?
                        .flatten()
                        .ok_or_else(|| offset_error(true))?
                };
                let offset = text
                    .parse::<astersql_types::pg_numeric::PgNumeric>()
                    .map_err(|e| SessionError::new(e.to_string()))?;
                if text.eq_ignore_ascii_case("nan")
                    || offset.compare(&"0".parse().expect("zero")) == std::cmp::Ordering::Less
                {
                    return Err(offset_error(false));
                }
                let mut result = windows::FrameBound::default();
                result.bound_type = kind;
                result.set_numeric_range(
                    offset,
                    spec.OrderBy[0].NullsFirst.unwrap_or(spec.OrderBy[0].Desc),
                );
                if PG_CAST_TABLE.with(|slot| {
                    slot.borrow().as_ref().is_some_and(|table| {
                        matches!(
                            relational_expression_type(&spec.OrderBy[0].Expr, table).GetType(),
                            astersql_parser_mysql::r#type::TypeFloat
                                | astersql_parser_mysql::r#type::TypeDouble
                        )
                    })
                }) {
                    result.set_floating_range();
                }
                return Ok(result);
            }
            if b.UnBounded {
                return Ok(windows::FrameBound::unbounded(kind));
            }
            if b.Type == ast::BoundType::CurrentRow {
                return Ok(windows::FrameBound::default());
            }
            let value = b
                .Expr
                .as_ref()
                .map(|e| evaluate(e, &rows[row_index].1))
                .transpose()?
                .flatten()
                .ok_or_else(|| offset_error(true))?;
            let n = value.parse::<u64>().map_err(|_| offset_error(false))?;
            Ok(if b.Type == ast::BoundType::Preceding {
                windows::FrameBound::preceding(n)
            } else {
                windows::FrameBound::following(n)
            })
        };
        let frame = if let Some(f) = &spec.Frame {
            if f.Type == ast::FrameType::Groups && spec.OrderBy.is_empty() {
                return Err(SessionError::new("GROUPS mode requires an ORDER BY clause"));
            }
            let start = &f.Extent.Start;
            let end = &f.Extent.End;
            if (start.UnBounded && start.Type == ast::BoundType::Following)
                || (end.UnBounded && end.Type == ast::BoundType::Preceding)
                || (start.Type == ast::BoundType::CurrentRow
                    && end.Type == ast::BoundType::Preceding)
                || (start.Type == ast::BoundType::Following
                    && end.Type != ast::BoundType::Following)
            {
                return Err(SessionError::new("invalid window frame bounds"));
            }
            Some(windows::WindowFrame {
                exclusion: match f.Exclusion {
                    ast::FrameExclusion::NoOthers => windows::FrameExclusion::NoOthers,
                    ast::FrameExclusion::CurrentRow => windows::FrameExclusion::CurrentRow,
                    ast::FrameExclusion::Group => windows::FrameExclusion::Group,
                    ast::FrameExclusion::Ties => windows::FrameExclusion::Ties,
                },
                frame_type: if f.Type == ast::FrameType::Rows {
                    windows::FrameType::Rows
                } else {
                    windows::FrameType::Range
                },
                start: bound(start, true)?,
                end: bound(end, false)?,
            })
        } else if spec.OrderBy.is_empty() {
            None
        } else {
            Some(windows::WindowFrame {
                exclusion: Default::default(),
                frame_type: windows::FrameType::Range,
                start: windows::FrameBound::unbounded(windows::BoundType::Preceding),
                end: windows::FrameBound::default(),
            })
        };
        // Keys are already sorted using the SQL comparator. Dense peer ordinals
        // make GROUPS offsets distances between groups, including multi-key and
        // NULL peers. Reuse the physical RANGE processor on those ordinals;
        // explicit numeric RANGE alone uses the original typed key below.
        let mut peer = 0i64;
        let mut input = Vec::with_capacity(keyed.len());
        for (i, (index, keys)) in keyed.iter().enumerate() {
            if i > 0
                && keys
                    .iter()
                    .zip(&keyed[i - 1].1)
                    .zip(&spec.OrderBy)
                    .any(|((a, b), item)| {
                        !relational_order_compare(
                            a.as_deref(),
                            b.as_deref(),
                            item.Desc,
                            item.NullsFirst,
                        )
                        .is_eq()
                    })
            {
                peer += 1;
            }
            let value = evaluate(argument, &rows[*index].1)?
                .map(|v| {
                    v.parse::<i64>()
                        .map(windows::Value::Int)
                        .map_err(|e| session_error("last_value integer", e))
                })
                .transpose()?
                .unwrap_or(windows::Value::Null);
            let key = if numeric_range {
                keys[0]
                    .as_ref()
                    .map(|v| {
                        v.parse::<astersql_types::pg_numeric::PgNumeric>()
                            .map(|_| windows::Value::Text(v.clone()))
                            .map_err(|_| {
                                SessionError::new("numeric RANGE requires a numeric ORDER BY key")
                            })
                    })
                    .transpose()?
                    .unwrap_or(windows::Value::Null)
            } else {
                windows::Value::Int(peer)
            };
            input.push(vec![key, value]);
        }
        let plan = windows::PhysicalWindowPlan {
            schema_columns: 3,
            partition_by: vec![],
            order_by: vec![windows::OrderBy {
                column: 0,
                descending: numeric_range && spec.OrderBy[0].Desc,
            }],
            window_functions: vec![Box::new(windows::LastValue::new(1))],
            frame,
            pipelined_enabled: false,
        };
        let mut executor = windows::build(
            plan,
            Box::new(windows::VecChunkExecutor::new(vec![windows::Chunk::new(
                input,
            )])),
            false,
        )
        .map_err(|e| SessionError::new(e.to_string()))?;
        let context = windows::ExecContext::default();
        let result = (|| {
            executor
                .open(&context)
                .map_err(|e| SessionError::new(e.to_string()))?;
            let mut output = windows::Chunk::default();
            let mut offset = 0;
            loop {
                executor
                    .next(&context, &mut output)
                    .map_err(|e| SessionError::new(e.to_string()))?;
                if output.rows.is_empty() {
                    return Err(SessionError::new("missing last_value result"));
                }
                if position < offset + output.rows.len() {
                    return match output.rows[position - offset].last() {
                        Some(windows::Value::Int(v)) => Ok(Some(v.to_string())),
                        Some(windows::Value::Null) => Ok(None),
                        _ => Err(SessionError::new("invalid last_value result")),
                    };
                }
                offset += output.rows.len();
            }
        })();
        let closed = executor
            .close()
            .map_err(|e| SessionError::new(e.to_string()));
        return result.and_then(|v| closed.map(|_| v));
    }
    if matches!(Name.to_ascii_lowercase().as_str(), "row_number" | "rank") {
        use astersql_executor::windows;
        // Feed peer identities to the shared rank state. Equality must use the
        // same comparator as sorting (e.g. numeric 10 and 10.00 are peers),
        // rather than the textual rendering of a typed key.
        let mut peer = 0i64;
        let mut input = Vec::with_capacity(keyed.len());
        for (index, (_, keys)) in keyed.iter().enumerate() {
            if index > 0
                && keys.iter().zip(&keyed[index - 1].1).zip(&spec.OrderBy).any(
                    |((left, right), item)| {
                        !relational_order_compare(
                            left.as_deref(),
                            right.as_deref(),
                            item.Desc,
                            item.NullsFirst,
                        )
                        .is_eq()
                    },
                )
            {
                peer += 1;
            }
            input.push(vec![windows::Value::Int(peer)]);
        }
        let function: Box<dyn windows::WindowFunction> = if Name.eq_ignore_ascii_case("rank") {
            Box::new(windows::Rank::default())
        } else {
            Box::new(windows::RowNumber::default())
        };
        let plan = windows::PhysicalWindowPlan {
            schema_columns: 2,
            partition_by: vec![],
            order_by: vec![],
            window_functions: vec![function],
            frame: None,
            pipelined_enabled: false,
        };
        let mut executor = windows::build(
            plan,
            Box::new(windows::VecChunkExecutor::new(vec![windows::Chunk::new(
                input,
            )])),
            false,
        )
        .map_err(|e| SessionError::new(e.to_string()))?;
        let context = windows::ExecContext::default();
        let result = (|| {
            executor
                .open(&context)
                .map_err(|e| SessionError::new(e.to_string()))?;
            let mut output = windows::Chunk::default();
            let mut offset = 0;
            loop {
                executor
                    .next(&context, &mut output)
                    .map_err(|e| SessionError::new(e.to_string()))?;
                if output.rows.is_empty() {
                    return Err(SessionError::new("missing window rank result"));
                }
                if position < offset + output.rows.len() {
                    return match output.rows[position - offset].last() {
                        Some(windows::Value::Int(value)) => Ok(Some(value.to_string())),
                        Some(windows::Value::UInt(value)) => Ok(Some(value.to_string())),
                        _ => Err(SessionError::new("invalid window rank result")),
                    };
                }
                offset += output.rows.len();
            }
        })();
        let closed = executor
            .close()
            .map_err(|e| SessionError::new(e.to_string()));
        return result.and_then(|value| closed.map(|_| value));
    }
    if spec
        .Frame
        .as_ref()
        .is_some_and(|f| f.Exclusion != ast::FrameExclusion::NoOthers)
        && matches!(
            Name.to_ascii_lowercase().as_str(),
            "last_value"
                | "first_value"
                | "nth_value"
                | "sum"
                | "count"
                | "min"
                | "max"
                | "min_count"
                | "max_count"
                | "var_pop"
        )
    {
        // Only the typed shared window path above can apply non-contiguous
        // frames. Never silently ignore exclusion in the legacy evaluator.
        return Err(SessionError::with_source(
            "EXCLUDE is not supported for this window function signature",
            astersql_errors::SharedError::new(super::pg_array::PgArrayError {
                state: "0A000",
                message: "EXCLUDE is not supported for this window function signature".into(),
                position: None,
            }),
        ));
    }
    let argument = |index: usize, offset: usize| -> SessionResult<Option<String>> {
        Args.get(offset)
            .map(|argument| evaluate(argument, &rows[index].1))
            .unwrap_or(Ok(None))
    };
    let order_key = |index: usize| -> SessionResult<Vec<Option<String>>> {
        spec.OrderBy
            .iter()
            .map(|item| evaluate(&item.Expr, &rows[index].1))
            .collect()
    };
    let bound_offset = |bound: &ast::FrameBound| -> SessionResult<usize> {
        let Some(expression) = bound.Expr.as_ref() else {
            return Ok(0);
        };
        evaluate(expression, &rows[row_index].1)?
            .ok_or_else(|| SessionError::new("window frame offset cannot be NULL"))?
            .parse::<usize>()
            .map_err(|error| session_error("parse ROWS window frame offset", error))
    };
    let (frame_start, frame_end) = if let Some(frame) = spec
        .Frame
        .as_ref()
        .filter(|frame| frame.Type == ast::FrameType::Rows)
    {
        let start = match frame.Extent.Start.Type {
            ast::BoundType::Preceding if frame.Extent.Start.UnBounded => 0,
            ast::BoundType::Preceding => {
                position.saturating_sub(bound_offset(&frame.Extent.Start)?)
            }
            ast::BoundType::CurrentRow => position,
            ast::BoundType::Following if frame.Extent.Start.UnBounded => partition.len(),
            ast::BoundType::Following => position
                .saturating_add(bound_offset(&frame.Extent.Start)?)
                .min(partition.len()),
        };
        let end = match frame.Extent.End.Type {
            ast::BoundType::Preceding if frame.Extent.End.UnBounded => 0,
            ast::BoundType::Preceding => {
                let offset = bound_offset(&frame.Extent.End)?;
                if offset > position {
                    0
                } else {
                    position - offset + 1
                }
            }
            ast::BoundType::CurrentRow => position + 1,
            ast::BoundType::Following if frame.Extent.End.UnBounded => partition.len(),
            ast::BoundType::Following => position
                .saturating_add(bound_offset(&frame.Extent.End)?)
                .saturating_add(1)
                .min(partition.len()),
        };
        (start, end)
    } else if spec.OrderBy.is_empty() {
        (0, partition.len())
    } else {
        (0, position + 1)
    };
    let frame = if frame_start < frame_end {
        &partition[frame_start..frame_end]
    } else {
        &partition[0..0]
    };
    match Name.to_ascii_lowercase().as_str() {
        "row_number" => Ok(Some((position + 1).to_string())),
        "rank" | "dense_rank" => {
            let current = order_key(row_index)?;
            let prior = partition[..position]
                .iter()
                .map(|index| order_key(*index))
                .collect::<SessionResult<Vec<_>>>()?;
            let rank = if Name.eq_ignore_ascii_case("rank") {
                prior
                    .iter()
                    .position(|key| key == &current)
                    .map_or(position + 1, |first| first + 1)
            } else {
                let mut distinct = Vec::new();
                for key in prior {
                    if !distinct.contains(&key) {
                        distinct.push(key);
                    }
                }
                distinct.len() + usize::from(!distinct.contains(&current))
            };
            Ok(Some(rank.to_string()))
        }
        "sum" => {
            let mut total = rust_decimal::Decimal::new(0, 0);
            let mut has_value = false;
            for candidate in frame {
                if let Some(value) = argument(*candidate, 0)? {
                    let value = value
                        .parse::<rust_decimal::Decimal>()
                        .map_err(|error| session_error("parse SUM window value", error))?;
                    total = total
                        .checked_add(value)
                        .ok_or_else(|| SessionError::new("DECIMAL value is out of range"))?;
                    has_value = true;
                }
            }
            Ok(has_value.then(|| total.normalize().to_string()))
        }
        "count" => {
            let mut count = 0_usize;
            for candidate in frame {
                if Args.is_empty() || argument(*candidate, 0)?.is_some() {
                    count += 1;
                }
            }
            Ok(Some(count.to_string()))
        }
        "min_count" | "max_count" => {
            let values = frame
                .iter()
                .map(|candidate| argument(*candidate, 0))
                .collect::<SessionResult<Vec<_>>>()?;
            Ok(Some(
                relational_count_extrema(
                    values.into_iter().flatten(),
                    Name.eq_ignore_ascii_case("max_count"),
                )
                .to_string(),
            ))
        }
        "min" | "max" => {
            let mut selected: Option<String> = None;
            for candidate in frame {
                let Some(value) = argument(*candidate, 0)? else {
                    continue;
                };
                if selected.as_ref().is_none_or(|current| {
                    let ordering = relational_compare(&value, current);
                    (Name.eq_ignore_ascii_case("min") && ordering.is_lt())
                        || (Name.eq_ignore_ascii_case("max") && ordering.is_gt())
                }) {
                    selected = Some(value);
                }
            }
            Ok(selected)
        }
        "first_value" => frame.first().map_or(Ok(None), |index| argument(*index, 0)),
        "last_value" => frame.last().map_or(Ok(None), |index| argument(*index, 0)),
        "nth_value" => {
            let nth = Args
                .get(1)
                .and_then(|argument| evaluate(argument, &rows[row_index].1).ok())
                .flatten()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            if nth == 0 || nth > frame.len() {
                Ok(None)
            } else {
                argument(frame[nth - 1], 0)
            }
        }
        "lag" => {
            if position == 0 {
                Ok(None)
            } else {
                argument(partition[position - 1], 0)
            }
        }
        "lead" => {
            if position + 1 == partition.len() {
                Ok(None)
            } else {
                argument(partition[position + 1], 0)
            }
        }
        "var_pop" => {
            let mut values = Vec::new();
            for candidate in frame {
                if let Some(value) = argument(*candidate, 0)? {
                    values.push(
                        value
                            .parse::<f64>()
                            .map_err(|error| session_error("parse VAR_POP value", error))?,
                    );
                }
            }
            if values.is_empty() {
                return Ok(None);
            }
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            let variance = values
                .iter()
                .map(|value| (value - mean).powi(2))
                .sum::<f64>()
                / values.len() as f64;
            Ok(relational_float_string(variance))
        }
        _ => Err(SessionError::new(format!(
            "unsupported relational window function {Name}"
        ))),
    }
}

/// 按投影列表输出关系行。
pub(super) fn relational_expression_value_with_embed(
    expression: &ast::ExprNode,
    row: &HashMap<String, Option<String>>,
    embed_text: &dyn Fn(
        &[ast::ExprNode],
        &HashMap<String, Option<String>>,
    ) -> SessionResult<String>,
) -> SessionResult<Option<String>> {
    struct EmbedFinder(bool);
    impl ast::ExprNodeVisitor for EmbedFinder {
        fn Enter(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
            if let ast::ExprKind::Function { FnName, .. } = &input.Kind
                && FnName.L.eq_ignore_ascii_case("embed_text")
            {
                self.0 = true;
                return (input.clone(), true);
            }
            (input.clone(), false)
        }
        fn Leave(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
            (input.clone(), !self.0)
        }
    }
    let mut finder = EmbedFinder(false);
    let _ = expression.Accept(&mut finder);
    if !finder.0 {
        return relational_expression_value(expression, row);
    }

    struct EmbedVisitor<'a> {
        row: &'a HashMap<String, Option<String>>,
        embed_text:
            &'a dyn Fn(&[ast::ExprNode], &HashMap<String, Option<String>>) -> SessionResult<String>,
        error: Option<SessionError>,
    }
    impl ast::ExprNodeVisitor for EmbedVisitor<'_> {
        fn Enter(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
            if let ast::ExprKind::Function { FnName, Args, .. } = &input.Kind
                && FnName.L.eq_ignore_ascii_case("if")
                && Args.len() == 3
            {
                match relational_expression_value_with_embed(&Args[0], self.row, self.embed_text) {
                    Ok(condition) => {
                        let selected = if relational_truth(condition.as_deref()) == Some(true) {
                            &Args[1]
                        } else {
                            &Args[2]
                        };
                        return (selected.clone(), false);
                    }
                    Err(error) => {
                        self.error = Some(error);
                        return (input.clone(), true);
                    }
                }
            }
            (input.clone(), false)
        }

        fn Leave(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
            if let ast::ExprKind::Function { FnName, Args, .. } = &input.Kind
                && FnName.L.eq_ignore_ascii_case("embed_text")
            {
                return match (self.embed_text)(Args, self.row) {
                    Ok(value) if value == CONCRETE_NULL_VALUE => (ast::ExprNode::NullValue(), true),
                    Ok(value) => (ast::ExprNode::Value(value), true),
                    Err(error) => {
                        self.error = Some(error);
                        (input.clone(), false)
                    }
                };
            }
            (input.clone(), true)
        }
    }
    let mut visitor = EmbedVisitor {
        row,
        embed_text,
        error: None,
    };
    let (rewritten, _) = expression.Accept(&mut visitor);
    if let Some(error) = visitor.error {
        return Err(error);
    }
    relational_expression_value(&rewritten, row)
}

pub(super) fn project_relational_rows(
    database: &str,
    table_alias: &ast::CIStr,
    table: &astersql_meta_model::TableInfo,
    rows: &[RelationalRow],
    fields: &ast::FieldList,
    window_specs: &[ast::WindowSpec],
    embed_text: impl Fn(&[ast::ExprNode], &HashMap<String, Option<String>>) -> SessionResult<String>,
) -> SessionResult<(
    Vec<String>,
    Vec<Vec<String>>,
    Vec<Option<ConcreteResultField>>,
)> {
    enum Projection {
        Column(String, bool),
        Expression(ast::ExprNode),
        Window(ast::ExprNode),
    }
    let mut columns = Vec::new();
    let mut projections = Vec::new();
    let mut result_fields = Vec::new();
    let table_columns = table
        .Columns
        .iter()
        .map(|column| column.Name.L.as_str())
        .collect::<HashSet<_>>();
    for field in &fields.Fields {
        if let Some(wildcard) = field.WildCard.as_ref() {
            let targets_base_table = wildcard.Table.L.is_empty()
                || wildcard.Table.L == table_alias.L
                || wildcard.Table.L == table.Name.L;
            for column in table.Columns.iter().filter(|column| {
                if column.Hidden {
                    return false;
                }
                if wildcard.Table.L.is_empty() {
                    return true;
                }
                if targets_base_table {
                    !column.Name.L.contains('.')
                } else {
                    column
                        .Name
                        .L
                        .strip_prefix(&wildcard.Table.L)
                        .is_some_and(|suffix| suffix.starts_with('.'))
                }
            }) {
                let output_name = column
                    .Name
                    .O
                    .rsplit_once('.')
                    .map_or(column.Name.O.as_str(), |(_, name)| name);
                columns.push(output_name.to_owned());
                projections.push(Projection::Column(
                    column.Name.L.clone(),
                    column.GetType() == astersql_parser_mysql::r#type::TypeBit,
                ));
                result_fields.push(Some(ConcreteResultField {
                    column_origin: relational_column_origin(table, column),
                    column: column.clone(),
                    column_as_name: ast::NewCIStr(output_name),
                    table_name: table.Name.clone(),
                    table_as_name: table_alias.clone(),
                    db_name: ast::NewCIStr(database),
                }));
            }
            continue;
        }
        let expr = field
            .Expr
            .as_ref()
            .ok_or_else(|| SessionError::new("projected SELECT field requires an expression"))?;
        match &expr.Kind {
            ast::ExprKind::Column(column) => {
                let hidden_row_id =
                    column.Name.L == "_tidb_rowid" && !table.PKIsHandle && !table.IsCommonHandle;
                if !hidden_row_id && !table_columns.contains(column.Name.L.as_str()) {
                    return Err(SessionError::new(format!(
                        "Unknown column '{}' in 'field list'",
                        column.Name.O
                    )));
                }
                let header = if !field.AsName.O.is_empty() {
                    field.AsName.O.clone()
                } else {
                    column.Name.O.clone()
                };
                columns.push(header.clone());
                let column_info = table
                    .Columns
                    .iter()
                    .find(|candidate| candidate.Name.L == column.Name.L)
                    .cloned()
                    .unwrap_or_else(|| astersql_meta_model::ColumnInfo {
                        Name: column.Name.clone(),
                        FieldType: astersql_parser_types::NewFieldType(
                            astersql_parser_mysql::r#type::TypeLonglong,
                        ),
                        ..astersql_meta_model::ColumnInfo::default()
                    });
                projections.push(Projection::Column(
                    column.Name.L.clone(),
                    column_info.GetType() == astersql_parser_mysql::r#type::TypeBit,
                ));
                result_fields.push(Some(ConcreteResultField {
                    column_origin: relational_column_origin(table, &column_info),
                    column: column_info,
                    column_as_name: ast::NewCIStr(&header),
                    table_name: table.Name.clone(),
                    table_as_name: table_alias.clone(),
                    db_name: ast::NewCIStr(database),
                }));
            }
            ast::ExprKind::Parentheses(inner) if matches!(inner.Kind, ast::ExprKind::Column(_)) => {
                let ast::ExprKind::Column(column) = &inner.Kind else {
                    unreachable!("parenthesized column checked above")
                };
                let hidden_row_id =
                    column.Name.L == "_tidb_rowid" && !table.PKIsHandle && !table.IsCommonHandle;
                if !hidden_row_id && !table_columns.contains(column.Name.L.as_str()) {
                    return Err(SessionError::new(format!(
                        "Unknown column '{}' in 'field list'",
                        column.Name.O
                    )));
                }
                let header = if field.AsName.O.is_empty() {
                    column.Name.O.clone()
                } else {
                    field.AsName.O.clone()
                };
                columns.push(header.clone());
                let column_info = table
                    .Columns
                    .iter()
                    .find(|candidate| candidate.Name.L == column.Name.L)
                    .cloned()
                    .unwrap_or_else(|| astersql_meta_model::ColumnInfo {
                        Name: column.Name.clone(),
                        FieldType: astersql_parser_types::NewFieldType(
                            astersql_parser_mysql::r#type::TypeLonglong,
                        ),
                        ..astersql_meta_model::ColumnInfo::default()
                    });
                projections.push(Projection::Column(
                    column.Name.L.clone(),
                    column_info.GetType() == astersql_parser_mysql::r#type::TypeBit,
                ));
                result_fields.push(Some(ConcreteResultField {
                    column_origin: relational_column_origin(table, &column_info),
                    column: column_info,
                    column_as_name: ast::NewCIStr(&header),
                    table_name: table.Name.clone(),
                    table_as_name: table_alias.clone(),
                    db_name: ast::NewCIStr(database),
                }));
            }
            ast::ExprKind::WindowFunction { .. } => {
                let header = if field.AsName.O.is_empty() {
                    "window".to_owned()
                } else {
                    field.AsName.O.clone()
                };
                columns.push(header.clone());
                projections.push(Projection::Window(expr.clone()));
                result_fields.push(Some(relational_expression_result_field(
                    &header, expr, table,
                )));
            }
            _ => {
                let header = if !field.AsName.O.is_empty() {
                    field.AsName.O.clone()
                } else {
                    match &expr.Kind {
                        ast::ExprKind::ExplicitRow { .. } | ast::ExprKind::ImplicitRow { .. } => {
                            "row".to_owned()
                        }
                        ast::ExprKind::Array { .. } => "array".to_owned(),
                        ast::ExprKind::Value(value) => value.text(),
                        ast::ExprKind::Function { FnName, .. }
                            if FnName.L == "interval" && !field.OriginalText.is_empty() =>
                        {
                            field.OriginalText.clone()
                        }
                        ast::ExprKind::Function { FnName, .. } => {
                            format!("{}(...)", FnName.O)
                        }
                        _ => "expression".to_owned(),
                    }
                };
                columns.push(header.clone());
                projections.push(Projection::Expression(expr.clone()));
                result_fields.push(Some(relational_expression_result_field(
                    &header, expr, table,
                )));
            }
        }
    }
    let projected = rows
        .iter()
        .enumerate()
        .map(|(row_index, (_, row))| {
            projections
                .iter()
                .map(|projection| match projection {
                    Projection::Column(name, is_bit) => Ok(pg_bound_column_value(
                        name,
                        row.get(name).and_then(Option::as_ref).cloned(),
                    )?
                    .map(|value| {
                        if *is_bit
                            && let Some(hex) = value
                                .strip_prefix("0x")
                                .or_else(|| value.strip_prefix("0X"))
                            && hex.len() % 2 == 0
                            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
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
                            return String::from_utf8_lossy(&bytes).into_owned();
                        }
                        display_runtime_value(value)
                    })
                    .unwrap_or_else(|| SHOW_NULL_CELL.to_owned())),
                    Projection::Expression(expression) => {
                        relational_expression_value_with_embed(expression, row, &embed_text)
                            .map(|value| value.unwrap_or_else(|| SHOW_NULL_CELL.to_owned()))
                    }
                    Projection::Window(expression) => relational_window_value(
                        expression,
                        rows,
                        row_index,
                        window_specs,
                        relational_expression_value,
                    )
                    .map(|value| value.unwrap_or_else(|| SHOW_NULL_CELL.to_owned())),
                })
                .collect::<SessionResult<Vec<_>>>()
        })
        .collect::<SessionResult<Vec<_>>>()?;
    Ok((columns, projected, result_fields))
}

/// Count peers of the selected extrema using the relational evaluator's comparison contract.
pub(super) fn relational_count_extrema(
    values: impl IntoIterator<Item = String>,
    is_max: bool,
) -> i64 {
    let mut selected: Option<String> = None;
    let mut count = 0_i64;
    for value in values {
        let ordering = selected
            .as_ref()
            .map(|current| relational_compare(&value, current));
        if ordering.is_none_or(|ordering| {
            if is_max {
                ordering.is_gt()
            } else {
                ordering.is_lt()
            }
        }) {
            selected = Some(value);
            count = 1;
        } else if ordering.is_some_and(|ordering| ordering.is_eq()) {
            count = count.wrapping_add(1);
        }
    }
    count
}

/// Only the parser's PG integer markers select strict semantics; MySQL keeps its
/// existing conversion/warning path. NULL remains an absent SQL value.
pub(super) fn pg_integer_relational_value(
    expression: &ast::ExprNode,
    value: Option<String>,
    target: ast::CastFunctionType,
) -> SessionResult<Option<String>> {
    let value = pg_float4_cast_text_input(expression, value)?;
    use astersql_expression::{PgInt4Error, pg_cast_int2, pg_cast_int4, pg_cast_int8};
    fn supported(expr: &ast::ExprNode) -> bool {
        match &expr.Kind {
            ast::ExprKind::Value(v) => matches!(
                v.Datum,
                ast::ValueDatum::Null
                    | ast::ValueDatum::Int64(_)
                    | ast::ValueDatum::Uint64(_)
                    | ast::ValueDatum::String(_)
            ),
            ast::ExprKind::Parentheses(v) | ast::ExprKind::Unary { V: v, .. } => supported(v),
            ast::ExprKind::Binary { Op, L, R } => {
                matches!(Op.as_str(), "+" | "-" | "*") && supported(L) && supported(R)
            }
            _ => true, // Column types are checked before relational SELECT evaluation.
        }
    }
    let source = PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
    });
    if source.GetType() == astersql_parser_mysql::r#type::TypeNewDecimal {
        let bits = match target {
            ast::CastFunctionType::PostgreSQLInt2 => 16,
            ast::CastFunctionType::PostgreSQLInt4 => 32,
            _ => 64,
        };
        return value
            .map(|text| {
                text.parse::<astersql_types::pg_numeric::PgNumeric>()
                    .and_then(|n| n.to_signed(bits))
                    .map(|n| n.to_string())
                    .map_err(|error| {
                        SessionError::with_source(
                            error.to_string(),
                            astersql_errors::SharedError::new(error),
                        )
                    })
            })
            .transpose();
    }
    if matches!(
        source.GetType(),
        astersql_parser_mysql::r#type::TypeFloat | astersql_parser_mysql::r#type::TypeDouble
    ) {
        let bits = match target {
            ast::CastFunctionType::PostgreSQLInt2 => 16,
            ast::CastFunctionType::PostgreSQLInt4 => 32,
            _ => 64,
        };
        return value
            .map(|text| {
                let value = text
                    .parse::<f64>()
                    .map_err(|_| PgInt4Error::InvalidSyntax)
                    .and_then(|value| astersql_expression::pg_float_to_integer(value, bits));
                value.map(|n| n.to_string()).map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
            })
            .transpose();
    }
    let result = if supported(expression) {
        if target == ast::CastFunctionType::PostgreSQLInt8 {
            pg_cast_int8(value.as_deref())
        } else if target == ast::CastFunctionType::PostgreSQLInt2 {
            pg_cast_int2(value.as_deref()).map(|v| v.map(i64::from))
        } else {
            pg_cast_int4(value.as_deref()).map(|v| v.map(i64::from))
        }
    } else {
        Err(PgInt4Error::Unsupported)
    };
    result.map(|v| v.map(|n| n.to_string())).map_err(|error| {
        SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
    })
}

thread_local! {
    static PG_CAST_TABLE: std::cell::RefCell<Option<astersql_meta_model::TableInfo>> = const { std::cell::RefCell::new(None) };
}
pub(super) struct PgCastTable(Option<astersql_meta_model::TableInfo>);
impl PgCastTable {
    // CASE evaluation consumes the same bound column identity as explicit casts.
    pub(super) fn column_type(
        expression: &ast::ExprNode,
    ) -> Option<astersql_parser_types::FieldType> {
        PG_CAST_TABLE.with(|slot| {
            let table = slot.borrow();
            table
                .as_ref()
                .map(|table| relational_expression_type(expression, table))
        })
    }
    pub(super) fn enter(fields: &[ConcreteResultField]) -> Self {
        let mut table = astersql_meta_model::TableInfo::default();
        table.Columns = fields
            .iter()
            .map(|field| {
                let mut column = field.column.clone();
                // Derived expressions are bound by their projected names.
                if field.column_origin.is_none() {
                    column.Name = field.column_as_name.clone();
                }
                column
            })
            .collect();
        Self::enter_table(&table)
    }
    pub(super) fn enter_table(table: &astersql_meta_model::TableInfo) -> Self {
        Self(PG_CAST_TABLE.with(|slot| slot.replace(Some(table.clone()))))
    }
}
impl Drop for PgCastTable {
    fn drop(&mut self) {
        PG_CAST_TABLE.with(|slot| {
            slot.replace(self.0.take());
        });
    }
}
pub(super) fn pg_bool_session_error(error: astersql_expression::PgBoolError) -> SessionError {
    SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
}

/// The relational value carrier is text, so use catalog/AST types before converting.
pub(super) fn pg_boolean_relational_value(
    expression: &ast::ExprNode,
    target: &astersql_parser_types::types::FieldType,
    value: impl FnOnce() -> SessionResult<Option<String>>,
    enabled: bool,
) -> Option<SessionResult<Option<String>>> {
    // Character targets apply their typmod after the boolean output function.
    if target.PostgreSQLTextOid().is_some() {
        return None;
    }
    let kind = PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        if !enabled && table.is_none() {
            return Ok(None);
        }
        let empty = astersql_meta_model::TableInfo::default();
        let source = super::query::pg_integer_literal_type(expression).unwrap_or_else(|| {
            relational_expression_type(expression, table.as_ref().unwrap_or(&empty))
        });
        astersql_expression::pg_boolean_cast_kind(&source, target)
    });
    match kind {
        Ok(Some(kind)) => Some(value().and_then(|value| {
            astersql_expression::pg_boolean_cast(value.as_deref(), kind)
                .map_err(pg_bool_session_error)
        })),
        Ok(None) => None,
        Err(error) => Some(Err(pg_bool_session_error(error))),
    }
}

/// PG float4_numeric/float8_numeric use FLT_DIG/DBL_DIG (6/15 significant
/// digits), independent of float output settings. Apply typmod afterward.
pub(super) fn pg_numeric_source_value(
    expression: &ast::ExprNode,
    value: Option<String>,
    target: &astersql_parser_types::types::FieldType,
) -> SessionResult<Option<String>> {
    let source = PG_CAST_TABLE.with(|slot| {
        relational_expression_type(
            expression,
            slot.borrow()
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
    });
    let value = pg_float4_cast_text_input(expression, value)?;
    let value = if source.GetType() == astersql_parser_mysql::r#type::TypeFloat {
        astersql_expression::pg_cast_float4(value.as_deref())
            .map_err(|e| {
                SessionError::with_source(e.to_string(), astersql_errors::SharedError::new(e))
            })?
            .map(|v| {
                if v.is_finite() {
                    let text = format!("{v:.5e}");
                    let (mantissa, exponent) = text.split_once('e').unwrap();
                    format!(
                        "{}e{exponent}",
                        mantissa.trim_end_matches('0').trim_end_matches('.')
                    )
                } else {
                    v.to_string()
                }
            })
    } else if source.GetType() == astersql_parser_mysql::r#type::TypeDouble {
        astersql_expression::pg_cast_float8(value.as_deref())
            .map_err(|e| {
                SessionError::with_source(e.to_string(), astersql_errors::SharedError::new(e))
            })?
            .map(|v| {
                if v.is_finite() {
                    let text = format!("{v:.14e}");
                    let (mantissa, exponent) = text.split_once('e').unwrap();
                    format!(
                        "{}e{exponent}",
                        mantissa.trim_end_matches('0').trim_end_matches('.')
                    )
                } else {
                    v.to_string()
                }
            })
    } else {
        value
    };
    pg_numeric_relational_value(value, target)
}

/// PG numeric validation is shared by constant, row and parameter consumers.
pub(super) fn pg_numeric_relational_value(
    value: Option<String>,
    target: &astersql_parser_types::types::FieldType,
) -> SessionResult<Option<String>> {
    let numeric_error = |error: astersql_types::pg_numeric::PgNumericError| {
        SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
    };
    astersql_types::pg_numeric::PgNumeric::validate_modifier(target.GetFlen(), target.GetDecimal())
        .map_err(numeric_error)?;
    value
        .map(|text| {
            text.parse::<astersql_types::pg_numeric::PgNumeric>()
                .and_then(|value| value.apply_modifier(target.GetFlen(), target.GetDecimal()))
                .map(|value| value.to_string())
                .map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
        })
        .transpose()
}

/// Exact PG decimal literal evaluation, including unary signs. The unspecified
/// decimal type marks PG literals; MySQL decimal inference retains its typmod.
pub(super) fn pg_numeric_literal_value(
    expression: &ast::ExprNode,
) -> Option<SessionResult<String>> {
    fn spelling(expression: &ast::ExprNode) -> Option<String> {
        match &expression.Kind {
            ast::ExprKind::Value(value) if value.Type.GetFlen() == -1 => match &value.Datum {
                ast::ValueDatum::Decimal(text) => Some(text.clone()),
                _ => None,
            },
            // An unconstrained PG numeric cast preserves a decimal literal's
            // exact spelling through unary signs until the target cast checks it.
            ast::ExprKind::Cast {
                Expr,
                FunctionType: ast::CastFunctionType::PostgreSQLNumeric,
                Tp,
                ..
            } if Tp.GetFlen() == -1 && Tp.GetDecimal() == -1 => spelling(Expr),
            ast::ExprKind::Parentheses(inner) => spelling(inner),
            ast::ExprKind::Unary { Op, V } if Op == "+" => spelling(V),
            ast::ExprKind::Unary { Op, V } if Op == "-" => spelling(V).map(|text| {
                text.strip_prefix('-')
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("-{text}"))
            }),
            _ => None,
        }
    }
    Some(
        spelling(expression)?
            .parse::<astersql_types::pg_numeric::PgNumeric>()
            .map(|value| value.to_string())
            .map_err(|error| {
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            }),
    )
}

/// Typed parameter and row consumers share the direct binary32 text parser.
pub(super) fn pg_float4_relational_value(
    expression: &ast::ExprNode,
    value: Option<String>,
) -> SessionResult<Option<String>> {
    if let ast::ExprKind::Value(v) = &expression.Kind
        && let ast::ValueDatum::Float32(bits) = &v.Datum
    {
        if f32::from_bits(*bits).is_nan() {
            return Ok(Some(super::pg_array::runtime_float4_bytes(
                &bits.to_be_bytes(),
            )));
        }
        return Ok(Some(f64::from(f32::from_bits(*bits)).to_string()));
    }
    let source = PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
    });
    if source.GetType() == astersql_parser_mysql::r#type::TypeFloat
        && let Some(bytes) = value
            .as_deref()
            .and_then(super::row_codec::binary_runtime_bytes)
    {
        astersql_types::pg_array::float4_binary_input(&bytes)
            .map_err(|(s, m)| super::pg_array::PgArrayError {
                state: s,
                message: m.into(),
                position: None,
            })
            .map_err(|e| {
                SessionError::with_source(e.to_string(), astersql_errors::SharedError::new(e))
            })?;
        return Ok(value);
    }
    // Bound/stored float8 NaNs can use the private binary runtime representation.
    // Decode that source before narrowing, just as the float8 cast path does.
    let value = pg_float4_cast_text_input(expression, value)?;
    let result = if matches!(
        source.GetType(),
        astersql_parser_mysql::r#type::TypeFloat | astersql_parser_mysql::r#type::TypeDouble
    ) {
        value
            .as_deref()
            .map(|text| {
                text.parse::<f64>()
                    .map_err(|_| astersql_expression::PgFloat4Error::InvalidSyntax)
                    .and_then(astersql_expression::pg_narrow_float4)
            })
            .transpose()
    } else {
        astersql_expression::pg_cast_float4(value.as_deref())
    };
    result
        .map(|value| value.map(|number| f64::from(number).to_string()))
        .map_err(|error| {
            SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
        })
}

/// Preserve private binary64 constants and same-type casts before semantic text conversion.
pub(super) fn pg_float8_relational_value(
    expression: &ast::ExprNode,
    value: Option<String>,
) -> SessionResult<Option<String>> {
    if let ast::ExprKind::Value(v) = &expression.Kind
        && let ast::ValueDatum::Float64(bits) = &v.Datum
    {
        if f64::from_bits(*bits).is_nan() {
            return Ok(Some(super::pg_array::runtime_float4_bytes(
                &bits.to_be_bytes(),
            )));
        }
        return Ok(Some(f64::from_bits(*bits).to_string()));
    }
    let source = PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
    });
    if source.GetType() == astersql_parser_mysql::r#type::TypeDouble
        && let Some(bytes) = value
            .as_deref()
            .and_then(super::row_codec::binary_runtime_bytes)
    {
        astersql_types::pg_array::float8_binary_input(&bytes)
            .map_err(|(_, m)| SessionError::new(m))?;
        return Ok(value);
    }
    let value = pg_float4_cast_text_input(expression, value)?;
    // Widen the binary32 value, rather than interpreting its shortest decimal
    // rendering as a new binary64 value.
    if source.GetType() == astersql_parser_mysql::r#type::TypeFloat {
        return astersql_expression::pg_cast_float4(value.as_deref())
            .map(|value| value.map(|number| f64::from(number).to_string()))
            .map_err(|error| {
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            });
    }
    astersql_expression::pg_cast_float8(value.as_deref())
        .map(|value| value.map(|number| number.to_string()))
        .map_err(|error| {
            SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
        })
}

pub(super) fn pg_varchar_relational_value(
    value: Option<String>,
    target: &astersql_parser_types::types::FieldType,
    explicit: bool,
) -> SessionResult<Option<String>> {
    astersql_expression::pg_text_cast(
        value.as_deref(),
        false,
        target.PostgreSQLTextOid().unwrap(),
        target.GetFlen(),
        explicit,
    )
    .map_err(|error| {
        SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
    })
}

pub(super) fn pg_text_relational_cast(
    source: &ast::ExprNode,
    _row: &HashMap<String, Option<String>>,
    value: Option<String>,
    target: &astersql_parser_types::types::FieldType,
    explicit: bool,
) -> SessionResult<Option<String>> {
    let source_type = PG_CAST_TABLE.with(|slot| {
        let empty = astersql_meta_model::TableInfo::default();
        relational_expression_type(source, slot.borrow().as_ref().unwrap_or(&empty))
    });
    // bytea uses its output function before the target character constraints.
    // Never decode arbitrary octets as UTF-8 or expose the private hex carrier.
    let value = if pg_bytea_text_pair(&source_type, target) {
        value
            .map(|text| {
                let bytes = match super::row_codec::binary_runtime_bytes(&text) {
                    Some(bytes) => bytes,
                    None => astersql_types::pg_array::bytea_text_input(text.as_bytes())
                        .map_err(|e| pg_bytea_input_error(e.0, e.1))?,
                };
                Ok(astersql_types::pg_array::bytea_text_output(&bytes))
            })
            .transpose()?
    } else {
        pg_float4_cast_text_input(source, value)?
    };
    // Boolean values use bool output before shared character constraints, for
    // both explicit casts and assignment into character columns.
    let value = if source_type.GetFlag() & astersql_parser_mysql::r#type::IsBooleanFlag != 0 {
        astersql_expression::pg_boolean_cast(
            value.as_deref(),
            astersql_expression::PgBooleanCast::BoolToText,
        )
        .map_err(pg_bool_session_error)?
    } else {
        value
    };
    // SQL output coercion must use float8out, including its exponent spelling,
    // rather than the shared runtime's expanded decimal representation.
    let value = if source_type.GetType() == astersql_parser_mysql::r#type::TypeDouble {
        astersql_expression::pg_cast_float8(value.as_deref())
            .map(|value| {
                value.map(|number| astersql_types::pg_array::float8_text(number.to_bits()))
            })
            .map_err(|error| {
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            })?
    } else {
        value
    };
    astersql_expression::pg_text_cast(
        value.as_deref(),
        source_type.PostgreSQLTextOid() == Some(1042),
        target.PostgreSQLTextOid().unwrap(),
        target.GetFlen(),
        explicit,
    )
    .map_err(|error| {
        SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
    })
}

/// Strict date conversion for the PostgreSQL session consumer. MySQL retains
/// its existing loose temporal conversion and warning behavior.
pub(super) fn pg_date_relational_value(
    value: Option<String>,
    context: astersql_types::pg_temporal::PgDateContext,
) -> SessionResult<Option<String>> {
    value
        .map(|text| {
            astersql_types::pg_temporal::PgDate::parse_with_context(&text, context)
                .map(|date| date.to_string())
                .map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
        })
        .transpose()
}

/// PG time casts validate day-time values without MySQL duration normalization.
pub(super) fn pg_time_relational_value(
    value: Option<String>,
    precision: isize,
) -> SessionResult<Option<String>> {
    value
        .map(|text| {
            text.parse::<astersql_types::pg_temporal::PgTime>()
                .map(|time| time.round_precision(precision).to_string())
                .map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
        })
        .transpose()
}

/// A time has no calendar or timezone component. Keep 24:00 in the interval's
/// time component rather than carrying it into days, then apply target typmod.
pub(super) fn pg_time_to_interval_value(
    value: Option<String>,
    fields: isize,
    precision: isize,
) -> SessionResult<Option<String>> {
    use astersql_types::pg_temporal::{PgInterval, PgTime};
    value
        .map(|text| {
            text.parse::<PgTime>()
                .and_then(|time| {
                    PgInterval::from_components(0, 0, time.micros()).apply_typmod(fields, precision)
                })
                .map(|interval| interval.to_string())
                .map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
        })
        .transpose()
}

/// Interval-to-time ignores calendar components and wraps only elapsed time.
/// Neither value denotes an instant, so no session or machine timezone applies.
pub(super) fn pg_interval_to_time_value(
    value: Option<String>,
    precision: isize,
) -> SessionResult<Option<String>> {
    use astersql_types::pg_temporal::{PgInterval, PgTemporalError, PgTime};
    value
        .map(|text| {
            text.parse::<PgInterval>()
                .and_then(|interval| {
                    let components = interval.components();
                    if components == (i32::MAX, i32::MAX, i64::MAX)
                        || components == (i32::MIN, i32::MIN, i64::MIN)
                    {
                        return Err(PgTemporalError::Range);
                    }
                    PgTime::from_micros(components.2.rem_euclid(PgTime::END_OF_DAY))
                })
                .map(|time| time.round_precision(precision).to_string())
                .map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
        })
        .transpose()
}

/// Preserve interval source identity through prepared parameters and typed NULL.
pub(super) fn pg_interval_source(expression: &ast::ExprNode) -> bool {
    PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
        .GetType()
            == astersql_parser_mysql::r#type::TypePgInterval
    })
}

/// Resolve DATE identity from the AST and active catalog before reading a value.
pub(super) fn pg_date_source(expression: &ast::ExprNode) -> bool {
    PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
        .GetType()
            == astersql_parser_mysql::r#type::TypeDate
    })
}

/// Timestamp identity is fixed by the AST/catalog, including typed NULL.
pub(super) fn pg_timestamp_source(expression: &ast::ExprNode) -> bool {
    PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
        .GetType()
            == astersql_parser_mysql::r#type::TypeDatetime
    })
}

/// Resolve instantaneous source identity before inspecting its value or NULL.
pub(super) fn pg_timestamptz_source(expression: &ast::ExprNode) -> bool {
    PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
        .GetType()
            == astersql_parser_mysql::r#type::TypePgTimestampTz
    })
}

/// Drop the wall-clock time using floor division before the PG epoch. A timestamp
/// without time zone has no instant to shift using the session or host timezone.
pub(super) fn pg_timestamp_to_date_value(value: Option<String>) -> SessionResult<Option<String>> {
    use astersql_types::pg_temporal::{PgDate, PgTimestamp};
    value
        .map(|text| {
            let result = text.parse::<PgTimestamp>().and_then(|timestamp| {
                let days = match timestamp.micros() {
                    i64::MIN => i32::MIN,
                    i64::MAX => i32::MAX,
                    micros => micros.div_euclid(86_400_000_000) as i32,
                };
                PgDate::from_binary(&days.to_be_bytes())
            });
            result.map(|date| date.to_string()).map_err(|error| {
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            })
        })
        .transpose()
}

/// Extract the wall-clock time with a nonnegative remainder before the PG epoch.
/// Infinite timestamps have no time of day and PostgreSQL returns SQL NULL.
pub(super) fn pg_timestamp_to_time_value(
    value: Option<String>,
    precision: isize,
) -> SessionResult<Option<String>> {
    use astersql_types::pg_temporal::{PgTime, PgTimestamp};
    let Some(text) = value else { return Ok(None) };
    let result = text.parse::<PgTimestamp>().and_then(|timestamp| {
        if matches!(timestamp.micros(), i64::MIN | i64::MAX) {
            return Ok(None);
        }
        PgTime::from_micros(timestamp.micros().rem_euclid(PgTime::END_OF_DAY))
            .map(|time| Some(time.round_precision(precision).to_string()))
    });
    result.map_err(|error| {
        SessionError::with_source(error.to_string(), astersql_errors::SharedError::new(error))
    })
}

/// A typed DATE becomes a wall-clock midnight, independent of session timezone.
/// Check the narrower timestamp domain after widening the date epoch count.
pub(super) fn pg_date_to_timestamp_value(
    value: Option<String>,
    precision: isize,
) -> SessionResult<Option<String>> {
    use astersql_types::pg_temporal::{PgDate, PgTemporalError, PgTimestamp};
    value
        .map(|text| {
            let result = text.parse::<PgDate>().and_then(|date| {
                let days = i32::from_be_bytes(date.to_binary());
                let micros = match days {
                    i32::MIN => i64::MIN,
                    i32::MAX => i64::MAX,
                    _ => i64::from(days)
                        .checked_mul(86_400_000_000)
                        .ok_or(PgTemporalError::Range)?,
                };
                PgTimestamp::from_micros(micros)?.round_precision(precision)
            });
            result.map(|v| v.to_string()).map_err(|error| {
                SessionError::with_source(
                    error.to_string(),
                    astersql_errors::SharedError::new(error),
                )
            })
        })
        .transpose()
}

/// Timestamp typmod rounding uses signed PG epoch microseconds, not wall-clock seconds.
pub(super) fn pg_timestamp_relational_value(
    value: Option<String>,
    precision: isize,
    context: astersql_types::pg_temporal::PgDateContext,
) -> SessionResult<Option<String>> {
    value
        .map(|text| {
            astersql_types::pg_temporal::PgTimestamp::parse_with_context(&text, context)
                .and_then(|timestamp| timestamp.round_precision(precision))
                .map(|timestamp| timestamp.to_string())
                .map_err(|error| {
                    SessionError::with_source(
                        error.to_string(),
                        astersql_errors::SharedError::new(error),
                    )
                })
        })
        .transpose()
}

/// Decode private binary32 carriers only for an already typed source when a
/// semantic cast requests text. Public text values cannot forge typed inputs.
pub(super) fn pg_float4_cast_text_input(
    expression: &ast::ExprNode,
    value: Option<String>,
) -> SessionResult<Option<String>> {
    let source = PG_CAST_TABLE.with(|slot| {
        let table = slot.borrow();
        relational_expression_type(
            expression,
            table
                .as_ref()
                .unwrap_or(&astersql_meta_model::TableInfo::default()),
        )
    });
    if (source.GetType() == astersql_parser_mysql::r#type::TypeFloat
        || source.PostgreSQLArrayElement()
            == Some(astersql_parser_types::PostgreSQLArrayElement::Float4))
        && let Some(bytes) = value
            .as_deref()
            .and_then(super::row_codec::binary_runtime_bytes)
    {
        if source.PostgreSQLArrayElement().is_some() {
            return astersql_types::pg_array::PgArray::float4_from_binary(&bytes)
                .map_err(|e| SessionError::new(e.to_string()))?
                .to_text(b',')
                .map(Some)
                .map_err(|e| SessionError::new(e.to_string()));
        }
        let bits = astersql_types::pg_array::float4_binary_input(&bytes)
            .map_err(|(_, m)| SessionError::new(m))?;
        return Ok(Some(astersql_types::pg_array::float4_text(bits)));
    }
    if (source.GetType() == astersql_parser_mysql::r#type::TypeDouble
        || source.PostgreSQLArrayElement()
            == Some(astersql_parser_types::PostgreSQLArrayElement::Float8))
        && let Some(bytes) = value
            .as_deref()
            .and_then(super::row_codec::binary_runtime_bytes)
    {
        if source.PostgreSQLArrayElement().is_some() {
            return astersql_types::pg_array::PgArray::float8_from_binary(&bytes)
                .map_err(|e| SessionError::new(e.to_string()))?
                .to_text(b',')
                .map(Some)
                .map_err(|e| SessionError::new(e.to_string()));
        }
        let bits = astersql_types::pg_array::float8_binary_input(&bytes)
            .map_err(|(_, m)| SessionError::new(m))?;
        return Ok(Some(astersql_types::pg_array::float8_text(bits)));
    }
    Ok(value)
}

/// Explicit typed text input reuses bytea's strict input function. The carrier
/// marker preserves arbitrary octets until the protocol codec consumes them.
pub(super) fn pg_text_bytea_cast(value: Option<String>) -> SessionResult<Option<String>> {
    value
        .map(|text| {
            astersql_types::pg_array::bytea_text_input(text.as_bytes())
                .map(|bytes| {
                    format!(
                        "__astersql_binary_hex__:{}",
                        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
                    )
                })
                .map_err(|e| pg_bytea_input_error(e.0, e.1))
        })
        .transpose()
}

pub(super) fn pg_bytea_input_error(state: &'static str, message: &str) -> SessionError {
    SessionError::with_source(
        message,
        astersql_errors::SharedError::new(super::pg_array::PgArrayError {
            state,
            message: message.into(),
            position: None,
        }),
    )
}

pub(super) fn pg_text_bytea_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypeBlob
        && target.GetCharset() == "binary"
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text reaches int4 through explicit input conversion only. Unknown
/// literals and NULLs lack the text identity and remain contextually typable.
pub(super) fn pg_text_int4_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypeLong
        && target.GetFlag() & astersql_parser_mysql::r#type::IsBooleanFlag == 0
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text reaches numeric only through explicit input conversion. Unknown
/// literals retain contextual typing and numeric arrays have their own contract.
pub(super) fn pg_text_numeric_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypeNewDecimal
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text uses the float8 input function only for explicit casts. Keep
/// assignment and common-type inference from admitting the I/O conversion.
pub(super) fn pg_text_float8_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypeDouble
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text uses the boolean input function only for explicit casts. Keep
/// assignment and common-type inference from admitting the I/O conversion.
pub(super) fn pg_text_bool_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetFlag() & astersql_parser_mysql::r#type::IsBooleanFlag != 0
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text reaches the date input function through explicit casts only.
/// Assignment and common-type inference must preserve the source text identity.
pub(super) fn pg_text_date_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypeDate
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text reaches the time input function through explicit casts only.
/// Assignment and common-type inference must preserve the source text identity.
pub(super) fn pg_text_time_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypeDuration
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text reaches the timestamp input function through explicit casts only.
/// Assignment and common-type inference must preserve the source text identity.
pub(super) fn pg_text_timestamp_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && matches!(
            target.GetType(),
            astersql_parser_mysql::r#type::TypeDatetime
                | astersql_parser_mysql::r#type::TypeTimestamp
        )
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text uses the timestamptz input function only for explicit casts.
pub(super) fn pg_text_timestamptz_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text uses the interval input function only for explicit casts.
pub(super) fn pg_text_interval_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypePgInterval
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text uses the UUID input function only for explicit casts.
pub(super) fn pg_text_uuid_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && target.GetType() == astersql_parser_mysql::r#type::TypePgUuid
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text uses the JSON input function only for explicit casts.
pub(super) fn pg_text_json_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && matches!(
            target.GetType(),
            astersql_parser_mysql::r#type::TypePgJson | astersql_parser_mysql::r#type::TypePgJsonb
        )
        && target.PostgreSQLArrayElement().is_none()
}

/// Typed text reaches int4[] input only through an explicit I/O cast.
pub(super) fn pg_text_int4_array_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    source.PostgreSQLTextOid() == Some(25)
        && source.PostgreSQLArrayElement().is_none()
        && target.PostgreSQLArrayElement()
            == Some(astersql_parser_types::PostgreSQLArrayElement::Int4)
}

/// PostgreSQL I/O coercion to character types is explicit or assignment-only.
/// Binary arrays have their own output carrier and must not enter bytea input.
pub(super) fn pg_bytea_text_pair(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> bool {
    matches!(
        source.GetType(),
        astersql_parser_mysql::r#type::TypeBlob
            | astersql_parser_mysql::r#type::TypeString
            | astersql_parser_mysql::r#type::TypeVarString
    ) && source.GetCharset() == "binary"
        && source.PostgreSQLArrayElement().is_none()
        && (target.PostgreSQLTextOid().is_some()
            || (target.GetType() == astersql_parser_mysql::r#type::TypeBlob
                && target.GetCharset() != "binary"))
}

/// Shared explicit range I/O cast for typed parameter and row consumers.
pub(super) fn pg_int4range_cast(value: Option<String>) -> SessionResult<Option<String>> {
    value
        .map(|value| {
            astersql_types::pg_int4range::PgInt4Range::from_text_with(&value, |bound| {
                astersql_expression::pg_cast_int4(Some(bound))
                    .map(|n| n.expect("non-null endpoint"))
                    .map_err(|e| astersql_types::pg_int4range::PgInt4RangeError {
                        state: e.sqlstate(),
                        message: e.to_string(),
                    })
            })
            .map(|r| r.to_string())
            .map_err(|e| pg_int4range_error(&e))
        })
        .transpose()
}

/// Reject unrelated native conversions before evaluation, including zero rows
/// and typed NULL. Range I/O casts use the same explicit text bridge as UUID.
pub(super) fn pg_int4range_validate_cast(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> SessionResult<()> {
    use astersql_parser_mysql::r#type::*;
    let source_range = source.GetType() == TypePgInt4Range;
    let target_range = target.GetType() == TypePgInt4Range;
    if !source_range && !target_range {
        return Ok(());
    }
    let text_source = source.PostgreSQLArrayElement().is_none()
        && source.PostgreSQLRecordFields().is_none()
        && (source.PostgreSQLTextOid() == Some(25)
            || (matches!(source.GetType(), TypeVarString | TypeVarchar | TypeString)
                && source.GetCharset() != "binary"
                && source.PostgreSQLTextOid().is_none()));
    if (target_range && (source_range || text_source || source.GetType() == TypeNull))
        || (source_range && matches!(target.PostgreSQLTextOid(), Some(25 | 1042 | 1043)))
    {
        Ok(())
    } else {
        Err(pg_bytea_input_error(
            "42846",
            "cannot cast type to int4range",
        ))
    }
}

/// Preserve constructor hint fields through the existing function diagnostic bridge.
pub(super) fn pg_int4range_error(
    error: &astersql_types::pg_int4range::PgInt4RangeError,
) -> SessionError {
    let diagnostic = super::function_diagnostics::PgFunctionError {
        detail: None,
        state: error.state,
        message: error.message.clone(),
        position: None,
        hint: (error.state == "42601")
            .then_some("Valid values are \"[]\", \"[)\", \"(]\", and \"()\"."),
    };
    SessionError::with_source(
        error.to_string(),
        astersql_errors::SharedError::new(diagnostic),
    )
}

pub(super) fn pg_numrange_cast(value: Option<String>) -> SessionResult<Option<String>> {
    value
        .map(|v| {
            v.parse::<astersql_types::pg_numrange::PgNumRange>()
                .map(|r| r.to_string())
                .map_err(|e| pg_int4range_error(&e))
        })
        .transpose()
}

pub(super) fn pg_numrange_validate_cast(
    source: &astersql_parser_types::FieldType,
    target: &astersql_parser_types::FieldType,
) -> SessionResult<()> {
    use astersql_parser_mysql::r#type::*;
    let source_range = source.GetType() == TypePgNumRange;
    let target_range = target.GetType() == TypePgNumRange;
    if !source_range && !target_range {
        return Ok(());
    }
    let text_source = source.PostgreSQLArrayElement().is_none()
        && source.PostgreSQLRecordFields().is_none()
        && (source.PostgreSQLTextOid() == Some(25)
            || (matches!(source.GetType(), TypeVarString | TypeVarchar | TypeString)
                && source.GetCharset() != "binary"
                && source.PostgreSQLTextOid().is_none()));
    if (target_range && (source_range || text_source || source.GetType() == TypeNull))
        || (source_range && matches!(target.PostgreSQLTextOid(), Some(25 | 1042 | 1043)))
    {
        Ok(())
    } else {
        Err(pg_bytea_input_error(
            "42846",
            "cannot cast type to numrange",
        ))
    }
}
