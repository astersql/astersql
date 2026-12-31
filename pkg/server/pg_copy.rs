// Copyright 2026 AsterSQL.
//! PostgreSQL 18 COPY syntax parser, span-preserving AST, option validation,
//! and pre-execution rejection boundaries.

use crate::conn::{
    CancellationToken, ConnError, ConnResult, ProtocolResultSet, QueryResult, ResponseLifecycle,
    TiDBContext,
};
use crate::pg_conn::{
    CancellableWireMessage, CancellableWriteOutcome, FrameAdmission, FrontendPhase, MAX_MESSAGE,
    invalid, read_message_cancellable, sqlstate, temporal_error_detail, temporal_error_hint,
    write_error, write_error_position, write_function_error_with_severity, write_message,
    write_message_cancellable,
};
use crate::pg_session::{PgSession, SessionQuery};
use crate::pg_transport::PgTransport;
use astersql_parser_ast as ast;
use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_COPY_SQL_LENGTH: usize = 1 << 20;
const MAX_COPY_TOKENS: usize = 16_384;
const MAX_COPY_DEPTH: usize = 128;

/// Byte range `[start, end)` in the original PostgreSQL SQL text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl SourceSpan {
    pub(crate) const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub(crate) const fn merge(self, other: Self) -> Self {
        let start = if self.start <= other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end >= other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }

    /// 1-based UTF-8 character position for PostgreSQL ErrorResponse `P`.
    pub(crate) fn pg_position(self, sql: &str) -> Option<usize> {
        sql.get(..self.start)
            .map(|prefix| prefix.chars().count() + 1)
    }
}

/// Typed diagnostic from COPY parsing, option validation, or capability gating.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyError {
    pub(crate) state: &'static str,
    pub(crate) message: String,
    pub(crate) span: Option<SourceSpan>,
}

impl CopyError {
    pub(crate) fn new(
        state: &'static str,
        message: impl Into<String>,
        span: Option<SourceSpan>,
    ) -> Self {
        Self {
            state,
            message: message.into(),
            span,
        }
    }

    pub(crate) fn pg_position(&self, sql: &str) -> Option<usize> {
        self.span.and_then(|span| span.pg_position(sql))
    }

    pub(crate) fn into_parse_error(self) -> (&'static str, String) {
        (self.state, self.message)
    }
}

/// Identifier preserving unquoted folding vs. double-quoted exact case and source span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyIdentifier {
    pub(crate) value: String,
    pub(crate) quoted: bool,
    pub(crate) span: SourceSpan,
}

/// Optional database/schema-qualified relation target for COPY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyRelationName {
    pub(crate) database: Option<CopyIdentifier>,
    pub(crate) schema: Option<CopyIdentifier>,
    pub(crate) table: CopyIdentifier,
    pub(crate) span: SourceSpan,
}

/// Explicit `(col1, col2, ...)` column list for COPY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyColumnList {
    pub(crate) columns: Vec<CopyIdentifier>,
    pub(crate) span: SourceSpan,
}

/// Decoded PostgreSQL string literal with its original source span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyStringLiteral {
    pub(crate) value: String,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyDirection {
    From,
    To,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyFormat {
    Text,
    Csv,
    Binary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyHeader {
    Off,
    On,
    Match,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyOnError {
    Stop,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyLogVerbosity {
    Default,
    Verbose,
    Silent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyColumnSelection {
    All(SourceSpan),
    Columns {
        columns: Vec<CopyIdentifier>,
        span: SourceSpan,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyOptionEntry<T> {
    pub(crate) name_span: SourceSpan,
    pub(crate) value_span: SourceSpan,
    pub(crate) span: SourceSpan,
    pub(crate) value: T,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyOptions {
    pub(crate) format: Option<CopyOptionEntry<CopyFormat>>,
    pub(crate) freeze: Option<CopyOptionEntry<bool>>,
    pub(crate) delimiter: Option<CopyOptionEntry<CopyStringLiteral>>,
    pub(crate) null_string: Option<CopyOptionEntry<CopyStringLiteral>>,
    pub(crate) default_string: Option<CopyOptionEntry<CopyStringLiteral>>,
    pub(crate) header: Option<CopyOptionEntry<CopyHeader>>,
    pub(crate) quote: Option<CopyOptionEntry<CopyStringLiteral>>,
    pub(crate) escape: Option<CopyOptionEntry<CopyStringLiteral>>,
    pub(crate) force_quote: Option<CopyOptionEntry<CopyColumnSelection>>,
    pub(crate) force_not_null: Option<CopyOptionEntry<CopyColumnSelection>>,
    pub(crate) force_null: Option<CopyOptionEntry<CopyColumnSelection>>,
    pub(crate) on_error: Option<CopyOptionEntry<CopyOnError>>,
    pub(crate) reject_limit: Option<CopyOptionEntry<i64>>,
    pub(crate) encoding: Option<CopyOptionEntry<CopyStringLiteral>>,
    pub(crate) log_verbosity: Option<CopyOptionEntry<CopyLogVerbosity>>,
    pub(crate) span: Option<SourceSpan>,
}

/// Resolved character encoding for COPY data streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyEncoding {
    Utf8,
}

impl CopyEncoding {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF8",
        }
    }
}

/// Validate a PostgreSQL 18 COPY encoding name or alias against active shared codecs.
pub(crate) fn validate_copy_encoding(
    raw: &str,
    span: Option<SourceSpan>,
) -> Result<CopyEncoding, CopyError> {
    match crate::pg_session::resolve_pg_encoding(raw) {
        crate::pg_session::PgEncodingResolution::Supported("UTF8") => Ok(CopyEncoding::Utf8),
        crate::pg_session::PgEncodingResolution::Supported(other)
        | crate::pg_session::PgEncodingResolution::Unsupported(other) => Err(CopyError::new(
            "0A000",
            format!("unsupported COPY encoding \"{other}\"; only UTF8 is supported"),
            span,
        )),
        crate::pg_session::PgEncodingResolution::Invalid => Err(CopyError::new(
            "22023",
            format!("\"{raw}\" is not a valid encoding name"),
            span,
        )),
    }
}

impl CopyOptions {
    pub(crate) fn effective_format(&self) -> CopyFormat {
        self.format
            .as_ref()
            .map_or(CopyFormat::Text, |entry| entry.value)
    }

    pub(crate) fn effective_delimiter(&self) -> u8 {
        if let Some(entry) = &self.delimiter {
            return entry.value.value.as_bytes()[0];
        }
        match self.effective_format() {
            CopyFormat::Csv => b',',
            CopyFormat::Text | CopyFormat::Binary => b'\t',
        }
    }

    pub(crate) fn effective_null(&self) -> &str {
        if let Some(entry) = &self.null_string {
            return entry.value.value.as_str();
        }
        match self.effective_format() {
            CopyFormat::Csv => "",
            CopyFormat::Text | CopyFormat::Binary => "\\N",
        }
    }

    pub(crate) fn effective_quote(&self) -> u8 {
        self.quote
            .as_ref()
            .map_or(b'"', |entry| entry.value.value.as_bytes()[0])
    }

    pub(crate) fn effective_escape(&self) -> u8 {
        self.escape
            .as_ref()
            .map_or_else(|| self.effective_quote(), |entry| entry.value.value.as_bytes()[0])
    }

    pub(crate) fn effective_header(&self) -> CopyHeader {
        self.header
            .as_ref()
            .map_or(CopyHeader::Off, |entry| entry.value)
    }

    pub(crate) fn effective_on_error(&self) -> CopyOnError {
        self.on_error
            .as_ref()
            .map_or(CopyOnError::Stop, |entry| entry.value)
    }

    pub(crate) fn effective_encoding(
        &self,
        session_client_encoding: &str,
    ) -> Result<CopyEncoding, CopyError> {
        if let Some(entry) = &self.encoding {
            validate_copy_encoding(&entry.value.value, Some(entry.value_span))
        } else {
            validate_copy_encoding(session_client_encoding, None)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyQueryKind {
    Select,
    DmlReturning,
    DmlWithoutReturning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopySource {
    Table {
        relation: CopyRelationName,
        columns: Option<CopyColumnList>,
    },
    Query {
        sql: String,
        query_span: SourceSpan,
        span: SourceSpan,
        kind: CopyQueryKind,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyTarget {
    Stdin(SourceSpan),
    Stdout(SourceSpan),
    File(CopyStringLiteral),
    Program(CopyStringLiteral),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyWhereClause {
    pub(crate) condition: String,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyStatement {
    pub(crate) source: CopySource,
    pub(crate) direction: CopyDirection,
    pub(crate) direction_span: SourceSpan,
    pub(crate) target: CopyTarget,
    pub(crate) options: CopyOptions,
    pub(crate) where_clause: Option<CopyWhereClause>,
    pub(crate) span: SourceSpan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyDirective {
    Copy(CopyStatement),
    StartReplication { span: SourceSpan },
}

#[derive(Clone, Debug)]
enum TokenKind {
    Word { lower: String },
    QuotedIdent(String),
    String(String),
    Number(String),
    Symbol(u8),
}

#[derive(Clone, Debug)]
struct Token {
    span: SourceSpan,
    kind: TokenKind,
}

impl Token {
    fn word(&self, expected: &str) -> bool {
        matches!(&self.kind, TokenKind::Word { lower } if lower == expected)
    }

    fn symbol(&self, expected: u8) -> bool {
        matches!(self.kind, TokenKind::Symbol(symbol) if symbol == expected)
    }

    fn as_identifier(&self) -> Option<CopyIdentifier> {
        match &self.kind {
            TokenKind::Word { lower } => Some(CopyIdentifier {
                value: lower.clone(),
                quoted: false,
                span: self.span,
            }),
            TokenKind::QuotedIdent(value) => Some(CopyIdentifier {
                value: value.clone(),
                quoted: true,
                span: self.span,
            }),
            _ => None,
        }
    }
}

/// Fast peek for leading `COPY` or `START_REPLICATION` outside comments and empty
/// statements. Returns `false` for all ordinary SQL without altering its error path.
fn starts_with_copy_or_replication(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() || bytes[i] == b';' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return false;
            }
            continue;
        }
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            return false;
        }
        let start = i;
        i += 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$'))
        {
            i += 1;
        }
        let word = &sql[start..i];
        return word.eq_ignore_ascii_case("copy") || word.eq_ignore_ascii_case("start_replication");
    }
    false
}

fn parse_escape_string(sql: &str, start: usize) -> Result<(String, usize), CopyError> {
    let bytes = sql.as_bytes();
    let mut i = start + 2; // skip E'
    let mut out = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                if bytes.get(i + 1) == Some(&b'\'') {
                    out.push(b'\'');
                    i += 2;
                    continue;
                }
                i += 1;
                let value = String::from_utf8(out).map_err(|_| {
                    CopyError::new(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\"",
                        Some(SourceSpan::new(start, i)),
                    )
                })?;
                return Ok((value, i));
            }
            b'\\' => {
                let esc_start = i;
                i += 1;
                if i >= bytes.len() {
                    return Err(CopyError::new(
                        "42601",
                        "unterminated quoted string",
                        Some(SourceSpan::new(start, bytes.len())),
                    ));
                }
                match bytes[i] {
                    b'\\' => {
                        out.push(b'\\');
                        i += 1;
                    }
                    b'\'' => {
                        out.push(b'\'');
                        i += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        i += 1;
                    }
                    b'f' => {
                        out.push(0x0c);
                        i += 1;
                    }
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'x' => {
                        i += 1;
                        let hex_start = i;
                        let mut count = 0usize;
                        let mut val = 0u8;
                        while i < bytes.len() && count < 2 && bytes[i].is_ascii_hexdigit() {
                            val = (val << 4) | hex_digit(bytes[i]);
                            i += 1;
                            count += 1;
                        }
                        if count == 0 {
                            return Err(CopyError::new(
                                "22021",
                                "invalid hexadecimal escape sequence",
                                Some(SourceSpan::new(esc_start, i.min(bytes.len()))),
                            ));
                        }
                        if val == 0 {
                            return Err(CopyError::new(
                                "22021",
                                "invalid byte sequence for encoding \"UTF8\": 0x00",
                                Some(SourceSpan::new(esc_start, hex_start + count)),
                            ));
                        }
                        out.push(val);
                    }
                    b'u' | b'U' => {
                        let expected = if bytes[i] == b'u' { 4 } else { 8 };
                        i += 1;
                        let hex_end = i + expected;
                        let Some(hex) = sql.get(i..hex_end) else {
                            return Err(CopyError::new(
                                "22021",
                                "invalid Unicode escape sequence",
                                Some(SourceSpan::new(esc_start, bytes.len())),
                            ));
                        };
                        let code = u32::from_str_radix(hex, 16).map_err(|_| {
                            CopyError::new(
                                "22021",
                                "invalid Unicode escape sequence",
                                Some(SourceSpan::new(esc_start, hex_end)),
                            )
                        })?;
                        if code == 0 {
                            return Err(CopyError::new(
                                "22021",
                                "invalid byte sequence for encoding \"UTF8\": 0x00",
                                Some(SourceSpan::new(esc_start, hex_end)),
                            ));
                        }
                        let ch = char::from_u32(code).ok_or_else(|| {
                            CopyError::new(
                                "22021",
                                "invalid Unicode scalar value in escape sequence",
                                Some(SourceSpan::new(esc_start, hex_end)),
                            )
                        })?;
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        i = hex_end;
                    }
                    b'0'..=b'7' => {
                        let mut count = 0usize;
                        let mut val = 0u16;
                        while i < bytes.len() && count < 3 && (b'0'..=b'7').contains(&bytes[i]) {
                            val = (val << 3) | u16::from(bytes[i] - b'0');
                            i += 1;
                            count += 1;
                        }
                        let byte = (val & 0xff) as u8;
                        if byte == 0 {
                            return Err(CopyError::new(
                                "22021",
                                "invalid byte sequence for encoding \"UTF8\": 0x00",
                                Some(SourceSpan::new(esc_start, i)),
                            ));
                        }
                        out.push(byte);
                    }
                    _ => {
                        let ch = sql[i..].chars().next().unwrap();
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        i += ch.len_utf8();
                    }
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    Err(CopyError::new(
        "42601",
        "unterminated quoted string",
        Some(SourceSpan::new(start, bytes.len())),
    ))
}

fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => unreachable!(),
    }
}

fn lex_copy_sql(sql: &str) -> Result<Vec<Token>, CopyError> {
    if sql.len() > MAX_COPY_SQL_LENGTH {
        return Err(CopyError::new(
            "54000",
            "PG COPY SQL exceeds the 1 MiB limit",
            Some(SourceSpan::new(0, 0)),
        ));
    }
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut open_stack = Vec::new();

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            let comment_start = i;
            i += 2;
            let mut comment_depth = 1usize;
            while i < bytes.len() && comment_depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth != 0 {
                return Err(CopyError::new(
                    "42601",
                    "unterminated SQL comment",
                    Some(SourceSpan::new(comment_start, bytes.len())),
                ));
            }
            continue;
        }

        let start = i;
        let kind = if matches!(bytes[i], b'e' | b'E') && bytes.get(i + 1) == Some(&b'\'') {
            let (value, next) = parse_escape_string(sql, start)?;
            i = next;
            TokenKind::String(value)
        } else if bytes[i] == b'\'' {
            i += 1;
            let mut value = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        value.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                value.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(CopyError::new(
                    "42601",
                    "unterminated quoted string",
                    Some(SourceSpan::new(start, bytes.len())),
                ));
            }
            TokenKind::String(value)
        } else if bytes[i] == b'"' {
            i += 1;
            let mut value = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        value.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                value.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(CopyError::new(
                    "42601",
                    "unterminated quoted identifier",
                    Some(SourceSpan::new(start, bytes.len())),
                ));
            }
            if value.is_empty() {
                return Err(CopyError::new(
                    "42601",
                    "zero-length delimited identifier",
                    Some(SourceSpan::new(start, i)),
                ));
            }
            TokenKind::QuotedIdent(value)
        } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] >= 128 {
            let ch = sql[i..].chars().next().unwrap();
            i += ch.len_utf8();
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'_' | b'$')
                    || bytes[i] >= 128)
            {
                let ch = sql[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            TokenKind::Word {
                lower: sql[start..i].to_ascii_lowercase(),
            }
        } else if bytes[i].is_ascii_digit() {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            TokenKind::Number(sql[start..i].to_owned())
        } else {
            let symbol = bytes[i];
            i += 1;
            match symbol {
                b'(' => {
                    depth += 1;
                    if depth > MAX_COPY_DEPTH {
                        return Err(CopyError::new(
                            "54001",
                            "PG COPY SQL nesting exceeds 128 levels",
                            Some(SourceSpan::new(start, i)),
                        ));
                    }
                    open_stack.push(start);
                }
                b')' => {
                    depth = depth.checked_sub(1).ok_or_else(|| {
                        CopyError::new(
                            "42601",
                            "unmatched SQL parenthesis",
                            Some(SourceSpan::new(start, i)),
                        )
                    })?;
                    open_stack.pop();
                }
                _ => {}
            }
            TokenKind::Symbol(symbol)
        };

        tokens.push(Token {
            span: SourceSpan::new(start, i),
            kind,
        });
        if tokens.len() > MAX_COPY_TOKENS {
            return Err(CopyError::new(
                "54000",
                "PG COPY SQL exceeds the token limit",
                Some(SourceSpan::new(start, i)),
            ));
        }
    }

    if depth != 0 {
        let open = open_stack.pop().unwrap_or(bytes.len());
        return Err(CopyError::new(
            "42601",
            "unclosed SQL parenthesis",
            Some(SourceSpan::new(open, bytes.len())),
        ));
    }

    Ok(tokens)
}

struct Parser<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(sql: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            sql,
            tokens,
            pos: 0,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn eof_span(&self) -> SourceSpan {
        SourceSpan::new(self.sql.len(), self.sql.len())
    }

    fn current_span(&self) -> SourceSpan {
        self.peek().map_or_else(|| self.eof_span(), |tok| tok.span)
    }

    fn at_statement_end(&self) -> bool {
        self.peek().is_none_or(|tok| tok.symbol(b';'))
    }

    fn parse_directive(&mut self) -> Result<Option<CopyDirective>, CopyError> {
        while self.peek().is_some_and(|tok| tok.symbol(b';')) {
            self.pos += 1;
        }
        let Some(first) = self.peek().cloned() else {
            return Ok(None);
        };
        if first.word("start_replication") {
            let mut end = first.span.end;
            self.pos += 1;
            while let Some(tok) = self.peek() {
                if tok.symbol(b';') {
                    break;
                }
                end = tok.span.end;
                self.pos += 1;
            }
            while self.peek().is_some_and(|tok| tok.symbol(b';')) {
                self.pos += 1;
            }
            if let Some(extra) = self.peek() {
                return Err(CopyError::new(
                    "0A000",
                    "multiple statements with START_REPLICATION are not supported",
                    Some(extra.span),
                ));
            }
            return Ok(Some(CopyDirective::StartReplication {
                span: SourceSpan::new(first.span.start, end),
            }));
        }
        if !first.word("copy") {
            return Ok(None);
        }
        self.parse_copy().map(|stmt| Some(CopyDirective::Copy(stmt)))
    }

    fn parse_copy(&mut self) -> Result<CopyStatement, CopyError> {
        let copy_tok = self.next().unwrap().clone();
        let stmt_start = copy_tok.span.start;
        let mut options = CopyOptions::default();

        // Legacy `COPY BINARY table_name ...`: only treat `BINARY` as a format
        // modifier when followed by another identifier (not `FROM`/`TO`/`(`/`.`),
        // so a relation literally named `binary` still parses unambiguously.
        if self.peek().is_some_and(|tok| tok.word("binary"))
            && self.peek_at(1).is_some_and(|next| {
                next.as_identifier().is_some() && !next.word("from") && !next.word("to")
            })
        {
            let bin_tok = self.next().unwrap().clone();
            options.format = Some(CopyOptionEntry {
                name_span: bin_tok.span,
                value_span: bin_tok.span,
                span: bin_tok.span,
                value: CopyFormat::Binary,
            });
        }

        let source = if self.peek().is_some_and(|tok| tok.symbol(b'(')) {
            if options.format.is_some() {
                return Err(CopyError::new(
                    "42601",
                    "COPY BINARY cannot precede a parenthesized query",
                    Some(self.current_span()),
                ));
            }
            self.parse_query_source()?
        } else {
            self.parse_table_source()?
        };

        let direction_tok = self.peek().cloned().ok_or_else(|| {
            CopyError::new(
                "42601",
                "expected FROM or TO in COPY statement",
                Some(self.eof_span()),
            )
        })?;
        let direction = if direction_tok.word("from") {
            if matches!(source, CopySource::Query { .. }) {
                return Err(CopyError::new(
                    "42601",
                    "COPY query is only allowed with TO",
                    Some(direction_tok.span),
                ));
            }
            CopyDirection::From
        } else if direction_tok.word("to") {
            CopyDirection::To
        } else {
            return Err(CopyError::new(
                "42601",
                "expected FROM or TO in COPY statement",
                Some(direction_tok.span),
            ));
        };
        self.pos += 1;

        let target = self.parse_target(direction)?;
        let mut stmt_end = match &target {
            CopyTarget::Stdin(span) | CopyTarget::Stdout(span) => span.end,
            CopyTarget::File(lit) | CopyTarget::Program(lit) => lit.span.end,
        };

        // Optional legacy `[USING] DELIMITERS '<char>'` before `WITH` / options.
        if self.peek().is_some_and(|tok| tok.word("using")) {
            let using_span = self.next().unwrap().span;
            let delim_kw = self.peek().cloned().ok_or_else(|| {
                CopyError::new(
                    "42601",
                    "expected DELIMITERS after USING in COPY statement",
                    Some(self.eof_span()),
                )
            })?;
            if !delim_kw.word("delimiters") {
                return Err(CopyError::new(
                    "42601",
                    "expected DELIMITERS after USING in COPY statement",
                    Some(delim_kw.span),
                ));
            }
            self.pos += 1;
            let lit = self.expect_string("delimiter")?;
            let entry_span = using_span.merge(lit.span);
            set_unique_option(
                &mut options.delimiter,
                CopyOptionEntry {
                    name_span: using_span.merge(delim_kw.span),
                    value_span: lit.span,
                    span: entry_span,
                    value: lit,
                },
            )?;
            stmt_end = entry_span.end;
        } else if self.peek().is_some_and(|tok| tok.word("delimiters")) {
            let delim_kw = self.next().unwrap().clone();
            let lit = self.expect_string("delimiter")?;
            let entry_span = delim_kw.span.merge(lit.span);
            set_unique_option(
                &mut options.delimiter,
                CopyOptionEntry {
                    name_span: delim_kw.span,
                    value_span: lit.span,
                    span: entry_span,
                    value: lit,
                },
            )?;
            stmt_end = entry_span.end;
        }

        // Options: `[WITH] ( option [, ...] )` or legacy `[WITH] legacy_option ...`
        if self.peek().is_some_and(|tok| tok.word("with")) {
            let with_span = self.next().unwrap().span;
            if self.peek().is_some_and(|tok| tok.symbol(b'(')) {
                let opt_span = self.parse_modern_options(&mut options)?;
                let full_span = with_span.merge(opt_span);
                options.span = Some(match options.span {
                    Some(prev) => prev.merge(full_span),
                    None => full_span,
                });
                stmt_end = full_span.end;
            } else if self.at_statement_end() || self.peek().is_some_and(|tok| tok.word("where")) {
                return Err(CopyError::new(
                    "42601",
                    "expected COPY options after WITH",
                    Some(with_span),
                ));
            } else {
                let opt_span = self.parse_legacy_options(&mut options)?;
                let full_span = with_span.merge(opt_span);
                options.span = Some(match options.span {
                    Some(prev) => prev.merge(full_span),
                    None => full_span,
                });
                stmt_end = full_span.end;
            }
        } else if self.peek().is_some_and(|tok| tok.symbol(b'(')) {
            let opt_span = self.parse_modern_options(&mut options)?;
            options.span = Some(match options.span {
                Some(prev) => prev.merge(opt_span),
                None => opt_span,
            });
            stmt_end = opt_span.end;
        } else if !self.at_statement_end() && !self.peek().is_some_and(|tok| tok.word("where")) {
            let opt_span = self.parse_legacy_options(&mut options)?;
            options.span = Some(match options.span {
                Some(prev) => prev.merge(opt_span),
                None => opt_span,
            });
            stmt_end = opt_span.end;
        }

        // Optional `WHERE condition`
        let where_clause = if self.peek().is_some_and(|tok| tok.word("where")) {
            let where_tok = self.next().unwrap().clone();
            let cond_start_idx = self.pos;
            while let Some(tok) = self.peek() {
                if tok.symbol(b';') {
                    break;
                }
                self.pos += 1;
            }
            if self.pos == cond_start_idx {
                return Err(CopyError::new(
                    "42601",
                    "expected condition after COPY WHERE",
                    Some(where_tok.span),
                ));
            }
            let cond_start = self.tokens[cond_start_idx].span.start;
            let cond_end = self.tokens[self.pos - 1].span.end;
            let span = SourceSpan::new(where_tok.span.start, cond_end);
            stmt_end = cond_end;
            Some(CopyWhereClause {
                condition: self.sql[cond_start..cond_end].to_owned(),
                span,
            })
        } else {
            None
        };

        // Check trailing semicolons / unexpected tokens.
        if let Some(tok) = self.peek() {
            if tok.symbol(b';') {
                while self.peek().is_some_and(|t| t.symbol(b';')) {
                    self.pos += 1;
                }
                if let Some(extra) = self.peek() {
                    return Err(CopyError::new(
                        "42601",
                        "cannot insert multiple commands into a prepared statement",
                        Some(extra.span),
                    ));
                }
            } else {
                return Err(CopyError::new(
                    "42601",
                    "unexpected token in COPY statement",
                    Some(tok.span),
                ));
            }
        }

        let stmt = CopyStatement {
            source,
            direction,
            direction_span: direction_tok.span,
            target,
            options,
            where_clause,
            span: SourceSpan::new(stmt_start, stmt_end),
        };
        validate_copy_options(&stmt)?;
        Ok(stmt)
    }

    fn parse_query_source(&mut self) -> Result<CopySource, CopyError> {
        let open_idx = self.pos;
        let open_span = self.next().unwrap().span;
        let mut depth = 1usize;
        let mut close_idx = None;
        while let Some(tok) = self.peek() {
            if tok.symbol(b'(') {
                depth += 1;
            } else if tok.symbol(b')') {
                depth -= 1;
                if depth == 0 {
                    close_idx = Some(self.pos);
                    self.pos += 1;
                    break;
                }
            } else if tok.symbol(b';') {
                let semi_span = tok.span;
                let has_more = self
                    .peek_at(1)
                    .is_some_and(|next| !next.symbol(b')'));
                return Err(CopyError::new(
                    "42601",
                    if has_more {
                        "COPY query must contain a single statement"
                    } else {
                        "syntax error at or near \";\" in COPY query"
                    },
                    Some(semi_span),
                ));
            }
            self.pos += 1;
        }
        let close_idx = close_idx.ok_or_else(|| {
            CopyError::new(
                "42601",
                "unclosed parenthesis in COPY query",
                Some(open_span),
            )
        })?;
        let close_span = self.tokens[close_idx].span;
        if close_idx == open_idx + 1 {
            return Err(CopyError::new(
                "42601",
                "empty COPY query",
                Some(open_span.merge(close_span)),
            ));
        }
        let query_span = SourceSpan::new(
            self.tokens[open_idx + 1].span.start,
            self.tokens[close_idx - 1].span.end,
        );
        let query_sql = self.sql[query_span.start..query_span.end].to_owned();
        let kind = classify_copy_query(&query_sql, query_span)?;
        if self.peek().is_some_and(|tok| tok.symbol(b'(')) {
            return Err(CopyError::new(
                "42601",
                "column list is not allowed with COPY query",
                Some(self.current_span()),
            ));
        }
        Ok(CopySource::Query {
            sql: query_sql,
            query_span,
            span: open_span.merge(close_span),
            kind,
        })
    }

    fn parse_table_source(&mut self) -> Result<CopySource, CopyError> {
        if self.peek().is_some_and(|tok| tok.word("only"))
            && self.peek_at(1).is_some_and(|next| {
                next.as_identifier().is_some() && !next.word("from") && !next.word("to")
            })
        {
            return Err(CopyError::new(
                "42601",
                "ONLY is not supported in COPY",
                Some(self.current_span()),
            ));
        }
        let relation = self.parse_relation_name()?;
        let columns = if self.peek().is_some_and(|tok| tok.symbol(b'(')) {
            Some(self.parse_column_list()?)
        } else {
            None
        };
        Ok(CopySource::Table { relation, columns })
    }

    fn parse_relation_name(&mut self) -> Result<CopyRelationName, CopyError> {
        let first = self
            .peek()
            .and_then(Token::as_identifier)
            .ok_or_else(|| {
                CopyError::new(
                    "42601",
                    "expected relation name in COPY statement",
                    Some(self.current_span()),
                )
            })?;
        self.pos += 1;
        if !self.peek().is_some_and(|tok| tok.symbol(b'.')) {
            let span = first.span;
            return Ok(CopyRelationName {
                database: None,
                schema: None,
                table: first,
                span,
            });
        }
        self.pos += 1;
        let second = self
            .peek()
            .and_then(Token::as_identifier)
            .ok_or_else(|| {
                CopyError::new(
                    "42601",
                    "expected relation name after schema qualifier in COPY statement",
                    Some(self.current_span()),
                )
            })?;
        self.pos += 1;
        if !self.peek().is_some_and(|tok| tok.symbol(b'.')) {
            let span = first.span.merge(second.span);
            return Ok(CopyRelationName {
                database: None,
                schema: Some(first),
                table: second,
                span,
            });
        }
        self.pos += 1;
        let third = self
            .peek()
            .and_then(Token::as_identifier)
            .ok_or_else(|| {
                CopyError::new(
                    "42601",
                    "expected relation name after schema qualifier in COPY statement",
                    Some(self.current_span()),
                )
            })?;
        self.pos += 1;
        if self.peek().is_some_and(|tok| tok.symbol(b'.')) {
            return Err(CopyError::new(
                "42601",
                "improper qualified name (too many dotted names)",
                Some(first.span.merge(self.current_span())),
            ));
        }
        let span = first.span.merge(third.span);
        Ok(CopyRelationName {
            database: Some(first),
            schema: Some(second),
            table: third,
            span,
        })
    }

    fn parse_column_list(&mut self) -> Result<CopyColumnList, CopyError> {
        let open_span = self.next().unwrap().span; // '('
        if self.peek().is_some_and(|tok| tok.symbol(b')')) {
            let close_span = self.next().unwrap().span;
            return Err(CopyError::new(
                "42601",
                "empty column list in COPY statement",
                Some(open_span.merge(close_span)),
            ));
        }
        let mut columns = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let ident = self
                .peek()
                .and_then(Token::as_identifier)
                .ok_or_else(|| {
                    CopyError::new(
                        "42601",
                        "expected column name in COPY column list",
                        Some(self.current_span()),
                    )
                })?;
            self.pos += 1;
            if !seen.insert(ident.value.clone()) {
                return Err(CopyError::new(
                    "42701",
                    format!("column \"{}\" specified more than once", ident.value),
                    Some(ident.span),
                ));
            }
            columns.push(ident);
            if self.peek().is_some_and(|tok| tok.symbol(b',')) {
                self.pos += 1;
                continue;
            }
            if self.peek().is_some_and(|tok| tok.symbol(b')')) {
                let close_span = self.next().unwrap().span;
                return Ok(CopyColumnList {
                    columns,
                    span: open_span.merge(close_span),
                });
            }
            return Err(CopyError::new(
                "42601",
                "expected ',' or ')' in COPY column list",
                Some(self.current_span()),
            ));
        }
    }

    fn parse_target(&mut self, direction: CopyDirection) -> Result<CopyTarget, CopyError> {
        let tok = self.peek().cloned().ok_or_else(|| {
            CopyError::new(
                "42601",
                "expected COPY target (STDIN, STDOUT, PROGRAM, or filename)",
                Some(self.eof_span()),
            )
        })?;
        if tok.word("program") {
            self.pos += 1;
            let cmd = self.expect_string("PROGRAM")?;
            let span = tok.span.merge(cmd.span);
            return Ok(CopyTarget::Program(CopyStringLiteral {
                value: cmd.value,
                span,
            }));
        }
        if tok.word("stdin") {
            self.pos += 1;
            return match direction {
                CopyDirection::From => Ok(CopyTarget::Stdin(tok.span)),
                CopyDirection::To => Err(CopyError::new(
                    "42601",
                    "COPY TO cannot use STDIN; use STDOUT",
                    Some(tok.span),
                )),
            };
        }
        if tok.word("stdout") {
            self.pos += 1;
            return match direction {
                CopyDirection::To => Ok(CopyTarget::Stdout(tok.span)),
                CopyDirection::From => Err(CopyError::new(
                    "42601",
                    "COPY FROM cannot use STDOUT; use STDIN",
                    Some(tok.span),
                )),
            };
        }
        if let TokenKind::String(path) = tok.kind {
            self.pos += 1;
            return Ok(CopyTarget::File(CopyStringLiteral {
                value: path,
                span: tok.span,
            }));
        }
        Err(CopyError::new(
            "42601",
            "expected STDIN, STDOUT, PROGRAM, or filename in COPY statement",
            Some(tok.span),
        ))
    }

    fn expect_string(&mut self, option_name: &str) -> Result<CopyStringLiteral, CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(CopyError::new(
                "42601",
                format!("{option_name} requires a string value"),
                Some(self.eof_span()),
            ));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Err(CopyError::new(
                "42601",
                format!("{option_name} requires a parameter"),
                Some(tok.span),
            ));
        }
        match tok.kind {
            TokenKind::String(value) => {
                self.pos += 1;
                Ok(CopyStringLiteral {
                    value,
                    span: tok.span,
                })
            }
            _ => Err(CopyError::new(
                "42601",
                format!("{option_name} requires a string value"),
                Some(tok.span),
            )),
        }
    }

    fn parse_modern_options(&mut self, options: &mut CopyOptions) -> Result<SourceSpan, CopyError> {
        let open_span = self.next().unwrap().span; // '('
        if self.peek().is_some_and(|tok| tok.symbol(b')')) {
            let close_span = self.next().unwrap().span;
            return Err(CopyError::new(
                "42601",
                "empty COPY option list",
                Some(open_span.merge(close_span)),
            ));
        }
        loop {
            let name_ident = self
                .peek()
                .and_then(Token::as_identifier)
                .ok_or_else(|| {
                    CopyError::new(
                        "42601",
                        "expected COPY option name",
                        Some(self.current_span()),
                    )
                })?;
            self.pos += 1;
            let name_span = name_ident.span;

            match name_ident.value.as_str() {
                "format" => {
                    let (value, value_span) = self.parse_format_value()?;
                    set_unique_option(
                        &mut options.format,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "freeze" => {
                    let (value, value_span) = self.parse_optional_bool("freeze", name_span)?;
                    set_unique_option(
                        &mut options.freeze,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "delimiter" => {
                    let lit = self.expect_string("delimiter")?;
                    let value_span = lit.span;
                    set_unique_option(
                        &mut options.delimiter,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value: lit,
                        },
                    )?;
                }
                "null" => {
                    let lit = self.expect_string("null")?;
                    let value_span = lit.span;
                    set_unique_option(
                        &mut options.null_string,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value: lit,
                        },
                    )?;
                }
                "default" => {
                    let lit = self.expect_string("default")?;
                    let value_span = lit.span;
                    set_unique_option(
                        &mut options.default_string,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value: lit,
                        },
                    )?;
                }
                "header" => {
                    let (value, value_span) = self.parse_optional_header(name_span)?;
                    set_unique_option(
                        &mut options.header,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "quote" => {
                    let lit = self.expect_string("quote")?;
                    let value_span = lit.span;
                    set_unique_option(
                        &mut options.quote,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value: lit,
                        },
                    )?;
                }
                "escape" => {
                    let lit = self.expect_string("escape")?;
                    let value_span = lit.span;
                    set_unique_option(
                        &mut options.escape,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value: lit,
                        },
                    )?;
                }
                "force_quote" => {
                    let (value, value_span) = self.parse_column_selection("force_quote")?;
                    set_unique_option(
                        &mut options.force_quote,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "force_not_null" => {
                    let (value, value_span) = self.parse_column_selection("force_not_null")?;
                    set_unique_option(
                        &mut options.force_not_null,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "force_null" => {
                    let (value, value_span) = self.parse_column_selection("force_null")?;
                    set_unique_option(
                        &mut options.force_null,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "on_error" => {
                    let (value, value_span) = self.parse_on_error_value()?;
                    set_unique_option(
                        &mut options.on_error,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "reject_limit" => {
                    let (value, value_span) = self.parse_reject_limit_value()?;
                    set_unique_option(
                        &mut options.reject_limit,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                "encoding" => {
                    let lit = self.expect_string("encoding")?;
                    let value_span = lit.span;
                    set_unique_option(
                        &mut options.encoding,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value: lit,
                        },
                    )?;
                }
                "log_verbosity" => {
                    let (value, value_span) = self.parse_log_verbosity_value()?;
                    set_unique_option(
                        &mut options.log_verbosity,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span: name_span.merge(value_span),
                            value,
                        },
                    )?;
                }
                other => {
                    return Err(CopyError::new(
                        "42601",
                        format!("option \"{other}\" not recognized"),
                        Some(name_span),
                    ));
                }
            }

            if self.peek().is_some_and(|tok| tok.symbol(b',')) {
                self.pos += 1;
                continue;
            }
            if self.peek().is_some_and(|tok| tok.symbol(b')')) {
                let close_span = self.next().unwrap().span;
                return Ok(open_span.merge(close_span));
            }
            return Err(CopyError::new(
                "42601",
                "expected ',' or ')' in COPY option list",
                Some(self.current_span()),
            ));
        }
    }

    fn parse_legacy_options(&mut self, options: &mut CopyOptions) -> Result<SourceSpan, CopyError> {
        let start = self.current_span().start;
        let mut end = start;
        let mut parsed_any = false;
        while let Some(tok) = self.peek().cloned() {
            if tok.symbol(b';') || tok.word("where") {
                break;
            }
            parsed_any = true;
            if tok.word("binary") {
                self.pos += 1;
                set_unique_option(
                    &mut options.format,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: tok.span,
                        span: tok.span,
                        value: CopyFormat::Binary,
                    },
                )?;
                end = tok.span.end;
            } else if tok.word("csv") {
                self.pos += 1;
                set_unique_option(
                    &mut options.format,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: tok.span,
                        span: tok.span,
                        value: CopyFormat::Csv,
                    },
                )?;
                end = tok.span.end;
            } else if tok.word("header") {
                self.pos += 1;
                set_unique_option(
                    &mut options.header,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: tok.span,
                        span: tok.span,
                        value: CopyHeader::On,
                    },
                )?;
                end = tok.span.end;
            } else if tok.word("freeze") {
                self.pos += 1;
                set_unique_option(
                    &mut options.freeze,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: tok.span,
                        span: tok.span,
                        value: true,
                    },
                )?;
                end = tok.span.end;
            } else if tok.word("delimiter") {
                self.pos += 1;
                if self.peek().is_some_and(|t| t.word("as")) {
                    self.pos += 1;
                }
                let lit = self.expect_string("delimiter")?;
                let span = tok.span.merge(lit.span);
                set_unique_option(
                    &mut options.delimiter,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: lit.span,
                        span,
                        value: lit,
                    },
                )?;
                end = span.end;
            } else if tok.word("null") {
                self.pos += 1;
                if self.peek().is_some_and(|t| t.word("as")) {
                    self.pos += 1;
                }
                let lit = self.expect_string("null")?;
                let span = tok.span.merge(lit.span);
                set_unique_option(
                    &mut options.null_string,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: lit.span,
                        span,
                        value: lit,
                    },
                )?;
                end = span.end;
            } else if tok.word("quote") {
                self.pos += 1;
                if self.peek().is_some_and(|t| t.word("as")) {
                    self.pos += 1;
                }
                let lit = self.expect_string("quote")?;
                let span = tok.span.merge(lit.span);
                set_unique_option(
                    &mut options.quote,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: lit.span,
                        span,
                        value: lit,
                    },
                )?;
                end = span.end;
            } else if tok.word("escape") {
                self.pos += 1;
                if self.peek().is_some_and(|t| t.word("as")) {
                    self.pos += 1;
                }
                let lit = self.expect_string("escape")?;
                let span = tok.span.merge(lit.span);
                set_unique_option(
                    &mut options.escape,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: lit.span,
                        span,
                        value: lit,
                    },
                )?;
                end = span.end;
            } else if tok.word("encoding") {
                self.pos += 1;
                let lit = self.expect_string("encoding")?;
                let span = tok.span.merge(lit.span);
                set_unique_option(
                    &mut options.encoding,
                    CopyOptionEntry {
                        name_span: tok.span,
                        value_span: lit.span,
                        span,
                        value: lit,
                    },
                )?;
                end = span.end;
            } else if tok.word("force") {
                self.pos += 1;
                if self.peek().is_some_and(|t| t.word("quote")) {
                    let kw = self.next().unwrap().clone();
                    let name_span = tok.span.merge(kw.span);
                    let (value, value_span) = if self.peek().is_some_and(|t| t.symbol(b'*')) {
                        let star = self.next().unwrap().span;
                        (CopyColumnSelection::All(star), star)
                    } else {
                        let (cols, col_span) = self.parse_unparenthesized_column_list()?;
                        (
                            CopyColumnSelection::Columns {
                                columns: cols,
                                span: col_span,
                            },
                            col_span,
                        )
                    };
                    let span = name_span.merge(value_span);
                    set_unique_option(
                        &mut options.force_quote,
                        CopyOptionEntry {
                            name_span,
                            value_span,
                            span,
                            value,
                        },
                    )?;
                    end = span.end;
                } else if self.peek().is_some_and(|t| t.word("not"))
                    && self.peek_at(1).is_some_and(|t| t.word("null"))
                {
                    self.pos += 1;
                    let null_tok = self.next().unwrap().clone();
                    let name_span = tok.span.merge(null_tok.span);
                    let (cols, col_span) = self.parse_unparenthesized_column_list()?;
                    let span = name_span.merge(col_span);
                    set_unique_option(
                        &mut options.force_not_null,
                        CopyOptionEntry {
                            name_span,
                            value_span: col_span,
                            span,
                            value: CopyColumnSelection::Columns {
                                columns: cols,
                                span: col_span,
                            },
                        },
                    )?;
                    end = span.end;
                } else {
                    return Err(CopyError::new(
                        "42601",
                        "expected QUOTE or NOT NULL after FORCE in COPY statement",
                        Some(self.current_span()),
                    ));
                }
            } else {
                return Err(CopyError::new(
                    "42601",
                    "unrecognized COPY option",
                    Some(tok.span),
                ));
            }
        }
        if !parsed_any {
            return Err(CopyError::new(
                "42601",
                "expected COPY option",
                Some(self.current_span()),
            ));
        }
        Ok(SourceSpan::new(start, end))
    }

    fn parse_unparenthesized_column_list(
        &mut self,
    ) -> Result<(Vec<CopyIdentifier>, SourceSpan), CopyError> {
        let first = self
            .peek()
            .and_then(Token::as_identifier)
            .ok_or_else(|| {
                CopyError::new(
                    "42601",
                    "expected column name in COPY option",
                    Some(self.current_span()),
                )
            })?;
        let start = first.span.start;
        let mut end = first.span.end;
        self.pos += 1;
        let mut columns = vec![first];
        while self.peek().is_some_and(|tok| tok.symbol(b',')) {
            self.pos += 1;
            let next_col = self
                .peek()
                .and_then(Token::as_identifier)
                .ok_or_else(|| {
                    CopyError::new(
                        "42601",
                        "expected column name after ',' in COPY option",
                        Some(self.current_span()),
                    )
                })?;
            end = next_col.span.end;
            self.pos += 1;
            columns.push(next_col);
        }
        Ok((columns, SourceSpan::new(start, end)))
    }

    fn parse_format_value(&mut self) -> Result<(CopyFormat, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(CopyError::new(
                "42601",
                "format requires a parameter",
                Some(self.eof_span()),
            ));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Err(CopyError::new(
                "42601",
                "format requires a parameter",
                Some(tok.span),
            ));
        }
        let raw = match &tok.kind {
            TokenKind::Word { lower } => lower.as_str(),
            TokenKind::String(value) => value.as_str(),
            _ => {
                return Err(CopyError::new(
                    "42601",
                    "format requires a format name",
                    Some(tok.span),
                ));
            }
        };
        let format = match raw {
            "text" => CopyFormat::Text,
            "csv" => CopyFormat::Csv,
            "binary" => CopyFormat::Binary,
            other => {
                return Err(CopyError::new(
                    "22023",
                    format!("COPY format \"{other}\" not recognized"),
                    Some(tok.span),
                ));
            }
        };
        self.pos += 1;
        Ok((format, tok.span))
    }

    fn parse_optional_bool(
        &mut self,
        option_name: &str,
        name_span: SourceSpan,
    ) -> Result<(bool, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Ok((true, name_span));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Ok((true, name_span));
        }
        let parsed = match &tok.kind {
            TokenKind::Word { lower } => parse_bool_word(lower),
            TokenKind::String(value) => parse_bool_word(&value.trim().to_ascii_lowercase()),
            TokenKind::Number(num) => match num.as_str() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            },
            _ => None,
        };
        let Some(value) = parsed else {
            return Err(CopyError::new(
                "42601",
                format!("{option_name} requires a Boolean value"),
                Some(tok.span),
            ));
        };
        self.pos += 1;
        Ok((value, tok.span))
    }

    fn parse_optional_header(
        &mut self,
        name_span: SourceSpan,
    ) -> Result<(CopyHeader, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Ok((CopyHeader::On, name_span));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Ok((CopyHeader::On, name_span));
        }
        let parsed = match &tok.kind {
            TokenKind::Word { lower } => parse_header_word(lower),
            TokenKind::String(value) => parse_header_word(&value.trim().to_ascii_lowercase()),
            TokenKind::Number(num) => match num.as_str() {
                "1" => Some(CopyHeader::On),
                "0" => Some(CopyHeader::Off),
                _ => None,
            },
            _ => None,
        };
        let Some(value) = parsed else {
            return Err(CopyError::new(
                "22023",
                "header requires a Boolean value or \"match\"",
                Some(tok.span),
            ));
        };
        self.pos += 1;
        Ok((value, tok.span))
    }

    fn parse_column_selection(
        &mut self,
        option_name: &str,
    ) -> Result<(CopyColumnSelection, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(CopyError::new(
                "42601",
                format!("{option_name} requires a column list or *"),
                Some(self.eof_span()),
            ));
        };
        if tok.symbol(b'*') {
            self.pos += 1;
            return Ok((CopyColumnSelection::All(tok.span), tok.span));
        }
        if tok.symbol(b'(') {
            let list = self.parse_column_list()?;
            let span = list.span;
            return Ok((
                CopyColumnSelection::Columns {
                    columns: list.columns,
                    span,
                },
                span,
            ));
        }
        Err(CopyError::new(
            "42601",
            format!("argument to option \"{option_name}\" must be a list of column names or *"),
            Some(tok.span),
        ))
    }

    fn parse_on_error_value(&mut self) -> Result<(CopyOnError, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(CopyError::new(
                "42601",
                "on_error requires a parameter",
                Some(self.eof_span()),
            ));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Err(CopyError::new(
                "42601",
                "on_error requires a parameter",
                Some(tok.span),
            ));
        }
        let raw = match &tok.kind {
            TokenKind::Word { lower } => lower.as_str(),
            TokenKind::String(value) => value.as_str(),
            _ => {
                return Err(CopyError::new(
                    "42601",
                    "on_error requires a mode name",
                    Some(tok.span),
                ));
            }
        };
        let mode = match raw {
            "stop" => CopyOnError::Stop,
            "ignore" => CopyOnError::Ignore,
            other => {
                return Err(CopyError::new(
                    "22023",
                    format!("COPY on_error \"{other}\" not recognized"),
                    Some(tok.span),
                ));
            }
        };
        self.pos += 1;
        Ok((mode, tok.span))
    }

    fn parse_reject_limit_value(&mut self) -> Result<(i64, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(CopyError::new(
                "42601",
                "reject_limit requires a parameter",
                Some(self.eof_span()),
            ));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Err(CopyError::new(
                "42601",
                "reject_limit requires a parameter",
                Some(tok.span),
            ));
        }
        let (raw, span) = if tok.symbol(b'-') || tok.symbol(b'+') {
            let sign = if tok.symbol(b'-') { "-" } else { "+" };
            self.pos += 1;
            let Some(num_tok) = self.peek().cloned() else {
                return Err(CopyError::new(
                    "22023",
                    "REJECT_LIMIT must be an integer",
                    Some(tok.span),
                ));
            };
            let TokenKind::Number(digits) = num_tok.kind else {
                return Err(CopyError::new(
                    "22023",
                    "REJECT_LIMIT must be an integer",
                    Some(tok.span.merge(num_tok.span)),
                ));
            };
            self.pos += 1;
            (format!("{sign}{digits}"), tok.span.merge(num_tok.span))
        } else {
            match tok.kind {
                TokenKind::Number(digits) => {
                    self.pos += 1;
                    (digits, tok.span)
                }
                TokenKind::String(text) => {
                    self.pos += 1;
                    (text.trim().to_owned(), tok.span)
                }
                _ => {
                    return Err(CopyError::new(
                        "22023",
                        "REJECT_LIMIT must be an integer",
                        Some(tok.span),
                    ));
                }
            }
        };
        let value = raw.parse::<i64>().map_err(|_| {
            CopyError::new(
                "22023",
                format!("REJECT_LIMIT ({raw}) must be a valid bigint"),
                Some(span),
            )
        })?;
        if value <= 0 {
            return Err(CopyError::new(
                "22023",
                format!("REJECT_LIMIT ({value}) must be greater than zero"),
                Some(span),
            ));
        }
        Ok((value, span))
    }

    fn parse_log_verbosity_value(&mut self) -> Result<(CopyLogVerbosity, SourceSpan), CopyError> {
        let Some(tok) = self.peek().cloned() else {
            return Err(CopyError::new(
                "42601",
                "log_verbosity requires a parameter",
                Some(self.eof_span()),
            ));
        };
        if tok.symbol(b',') || tok.symbol(b')') {
            return Err(CopyError::new(
                "42601",
                "log_verbosity requires a parameter",
                Some(tok.span),
            ));
        }
        let raw = match &tok.kind {
            TokenKind::Word { lower } => lower.as_str(),
            TokenKind::String(value) => value.as_str(),
            _ => {
                return Err(CopyError::new(
                    "42601",
                    "log_verbosity requires a mode name",
                    Some(tok.span),
                ));
            }
        };
        let mode = match raw {
            "default" => CopyLogVerbosity::Default,
            "verbose" => CopyLogVerbosity::Verbose,
            "silent" => CopyLogVerbosity::Silent,
            other => {
                return Err(CopyError::new(
                    "22023",
                    format!("COPY log_verbosity \"{other}\" not recognized"),
                    Some(tok.span),
                ));
            }
        };
        self.pos += 1;
        Ok((mode, tok.span))
    }
}

fn parse_bool_word(word: &str) -> Option<bool> {
    match word {
        "true" | "t" | "on" | "yes" | "y" | "1" => Some(true),
        "false" | "f" | "off" | "no" | "n" | "0" => Some(false),
        _ => None,
    }
}

fn parse_header_word(word: &str) -> Option<CopyHeader> {
    if word == "match" {
        return Some(CopyHeader::Match);
    }
    parse_bool_word(word).map(|on| if on { CopyHeader::On } else { CopyHeader::Off })
}

fn set_unique_option<T>(
    slot: &mut Option<CopyOptionEntry<T>>,
    entry: CopyOptionEntry<T>,
) -> Result<(), CopyError> {
    if slot.is_some() {
        return Err(CopyError::new(
            "42601",
            "conflicting or redundant options",
            Some(entry.name_span),
        ));
    }
    *slot = Some(entry);
    Ok(())
}

fn is_side_effect_pg_function(schema: &str, name: &str) -> bool {
    (schema.is_empty() || schema == "pg_catalog")
        && matches!(
            name,
            "nextval"
                | "setval"
                | "set_config"
                | "pg_advisory_lock"
                | "pg_advisory_lock_shared"
                | "pg_try_advisory_lock"
                | "pg_try_advisory_lock_shared"
                | "pg_advisory_unlock"
                | "pg_advisory_unlock_shared"
                | "pg_advisory_unlock_all"
                | "pg_advisory_xact_lock"
                | "pg_advisory_xact_lock_shared"
                | "pg_try_advisory_xact_lock"
                | "pg_try_advisory_xact_lock_shared"
                | "pg_terminate_backend"
                | "pg_cancel_backend"
                | "pg_reload_conf"
        )
}

fn classify_copy_query(query_sql: &str, query_span: SourceSpan) -> Result<CopyQueryKind, CopyError> {
    if let Err((state, message)) = crate::pg_sql::check_returning_aliases(query_sql) {
        return Err(CopyError::new(state, message, Some(query_span)));
    }
    match SessionQuery::parse(query_sql) {
        Ok(Some(
            SessionQuery::Sequence(
                astersql_session::runtime::PgSequenceCommand::Value { next: true, .. }
                | astersql_session::runtime::PgSequenceCommand::Set { .. },
                _,
            ),
        )) => {
            return Err(CopyError::new(
                "0A000",
                "COPY query with side-effecting sequence function is not supported",
                Some(query_span),
            ));
        }
        Ok(Some(
            SessionQuery::CurrentSetting { .. }
            | SessionQuery::Sequence(
                astersql_session::runtime::PgSequenceCommand::Value { next: false, .. },
                Some(_),
            ),
        )) => return Ok(CopyQueryKind::Select),
        Ok(Some(_)) => {
            return Err(CopyError::new(
                "42601",
                "COPY query must be a SELECT statement",
                Some(query_span),
            ));
        }
        Err((state, message)) => return Err(CopyError::new(state, message, Some(query_span))),
        Ok(None) => {}
    }

    let catalog_err = match crate::pg_catalog::CatalogQuery::parse(query_sql) {
        Ok(Some(catalog)) => {
            if !catalog.parameter_oids().is_empty() {
                return Err(CopyError::new(
                    "42P02",
                    "parameters are not supported in COPY queries",
                    Some(query_span),
                ));
            }
            return Ok(CopyQueryKind::Select);
        }
        Ok(None) => None,
        Err(err) => Some(err),
    };

    let (source_sql, insertions) = crate::pg_sql::values_parameter_source(query_sql)
        .map_err(|(state, message)| CopyError::new(state, message, Some(query_span)))?;
    let (statements, _) = astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL)
        .ParseSQL(&source_sql, &[])
        .map_err(|error| {
            if let Some((state, message)) = catalog_err {
                CopyError::new(state, message, Some(query_span))
            } else if error
                .downcast_ref::<astersql_parser::PostgreSQLCapabilityError>()
                .is_some()
            {
                CopyError::new("0A000", error.to_string(), Some(query_span))
            } else {
                CopyError::new("42601", error.to_string(), Some(query_span))
            }
        })?;
    if statements.len() != 1 {
        return Err(CopyError::new(
            "42601",
            "COPY query must contain a single statement",
            Some(query_span),
        ));
    }

    struct QuerySafetyChecker {
        param_offset: Option<usize>,
        select_into: bool,
        select_lock: bool,
        table_shorthand: bool,
        side_effect_fn: Option<String>,
        has_dml: bool,
    }
    impl ast::Visitor for QuerySafetyChecker {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            let any = node.as_any();
            if let Some(expr) = any.downcast_ref::<ast::ExprNode>() {
                match &expr.Kind {
                    ast::ExprKind::ParamMarker { Offset } if self.param_offset.is_none() => {
                        self.param_offset = Some(*Offset);
                    }
                    ast::ExprKind::Function { Schema, FnName, .. }
                        if self.side_effect_fn.is_none()
                            && is_side_effect_pg_function(&Schema.L, &FnName.L) =>
                    {
                        self.side_effect_fn = Some(FnName.L.clone());
                    }
                    _ => {}
                }
            } else if let Some(select) = any.downcast_ref::<ast::SelectStmt>() {
                if select.Kind == ast::SelectStmtKind::Table {
                    self.table_shorthand = true;
                }
                if select.SelectIntoOpt.is_some() {
                    self.select_into = true;
                }
                if select.lock_info.is_some() {
                    self.select_lock = true;
                }
            } else if any.is::<ast::InsertStmt>()
                || any.is::<ast::UpdateStmt>()
                || any.is::<ast::DeleteStmt>()
            {
                self.has_dml = true;
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }

    let mut checker = QuerySafetyChecker {
        param_offset: None,
        select_into: false,
        select_lock: false,
        table_shorthand: false,
        side_effect_fn: None,
        has_dml: false,
    };
    statements[0].accept(&mut checker);

    if let Some(offset) = checker.param_offset {
        let adjusted = offset.saturating_sub(
            insertions
                .iter()
                .enumerate()
                .filter(|(index, start)| **start + 4 * index < offset)
                .count()
                * 4,
        );
        let pos = query_span.start + adjusted.min(query_sql.len());
        return Err(CopyError::new(
            "42P02",
            "parameters are not supported in COPY queries",
            Some(SourceSpan::new(pos, pos)),
        ));
    }

    let node = statements[0].as_any();
    if node.is::<ast::SelectStmt>() || node.is::<ast::SetOprStmt>() {
        if checker.table_shorthand {
            return Err(CopyError::new(
                "0A000",
                "COPY (TABLE ...) is not supported",
                Some(query_span),
            ));
        }
        if checker.select_into {
            return Err(CopyError::new(
                "0A000",
                "COPY (SELECT INTO) is not supported",
                Some(query_span),
            ));
        }
        if checker.select_lock {
            return Err(CopyError::new(
                "0A000",
                "COPY query must not have a FOR UPDATE/SHARE clause",
                Some(query_span),
            ));
        }
        if let Some(fn_name) = checker.side_effect_fn {
            return Err(CopyError::new(
                "0A000",
                format!("COPY query with side-effecting function \"{fn_name}\" is not supported"),
                Some(query_span),
            ));
        }
        if checker.has_dml {
            return Ok(CopyQueryKind::DmlReturning);
        }
        Ok(CopyQueryKind::Select)
    } else if let Some(insert) = node.downcast_ref::<ast::InsertStmt>() {
        Ok(if insert.Returning.is_empty() {
            CopyQueryKind::DmlWithoutReturning
        } else {
            CopyQueryKind::DmlReturning
        })
    } else if let Some(update) = node.downcast_ref::<ast::UpdateStmt>() {
        Ok(if update.Returning.is_empty() {
            CopyQueryKind::DmlWithoutReturning
        } else {
            CopyQueryKind::DmlReturning
        })
    } else if let Some(delete) = node.downcast_ref::<ast::DeleteStmt>() {
        Ok(if delete.Returning.is_empty() {
            CopyQueryKind::DmlWithoutReturning
        } else {
            CopyQueryKind::DmlReturning
        })
    } else {
        Err(CopyError::new(
            "42601",
            "COPY query must be a SELECT statement",
            Some(query_span),
        ))
    }
}

/// Validate PostgreSQL 18 option direction, format compatibility, and value rules.
fn validate_copy_options(stmt: &CopyStatement) -> Result<(), CopyError> {
    let is_from = stmt.direction == CopyDirection::From;
    let opts = &stmt.options;
    let format = opts.effective_format();

    // Query source without RETURNING.
    if let CopySource::Query {
        kind: CopyQueryKind::DmlWithoutReturning,
        span,
        ..
    } = &stmt.source
    {
        return Err(CopyError::new(
            "0A000",
            "COPY query must have a RETURNING clause",
            Some(*span),
        ));
    }

    // Direction-specific option checks.
    if !is_from {
        if let Some(where_clause) = &stmt.where_clause {
            return Err(CopyError::new(
                "0A000",
                "WHERE clause not allowed with COPY TO",
                Some(where_clause.span),
            ));
        }
        if let Some(entry) = &opts.freeze
            && entry.value
        {
            return Err(CopyError::new(
                "0A000",
                "COPY FREEZE only available using COPY FROM",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.default_string {
            return Err(CopyError::new(
                "0A000",
                "COPY DEFAULT only available using COPY FROM",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.header
            && entry.value == CopyHeader::Match
        {
            return Err(CopyError::new(
                "0A000",
                "COPY HEADER MATCH only available using COPY FROM",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.force_not_null {
            return Err(CopyError::new(
                "0A000",
                "COPY force not null available only in COPY FROM mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.force_null {
            return Err(CopyError::new(
                "0A000",
                "COPY force null available only in COPY FROM mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.on_error {
            return Err(CopyError::new(
                "0A000",
                "COPY ON_ERROR only available using COPY FROM",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.reject_limit {
            return Err(CopyError::new(
                "0A000",
                "COPY REJECT_LIMIT only available using COPY FROM",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.log_verbosity {
            return Err(CopyError::new(
                "0A000",
                "COPY LOG_VERBOSITY only available using COPY FROM",
                Some(entry.span),
            ));
        }
    } else if let Some(entry) = &opts.force_quote {
        return Err(CopyError::new(
            "0A000",
            "COPY force quote available only in COPY TO mode",
            Some(entry.span),
        ));
    }

    // Format compatibility checks.
    if format == CopyFormat::Binary {
        if let Some(entry) = &opts.delimiter {
            return Err(CopyError::new(
                "0A000",
                "cannot specify DELIMITER in BINARY mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.null_string {
            return Err(CopyError::new(
                "0A000",
                "cannot specify NULL in BINARY mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.default_string {
            return Err(CopyError::new(
                "0A000",
                "cannot specify DEFAULT in BINARY mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.header {
            return Err(CopyError::new(
                "0A000",
                "cannot specify HEADER in BINARY mode",
                Some(entry.span),
            ));
        }
    }

    if format != CopyFormat::Csv {
        if let Some(entry) = &opts.quote {
            return Err(CopyError::new(
                "0A000",
                "COPY quote available only in CSV mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.escape {
            return Err(CopyError::new(
                "0A000",
                "COPY escape available only in CSV mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.force_quote {
            return Err(CopyError::new(
                "0A000",
                "COPY force quote available only in CSV mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.force_not_null {
            return Err(CopyError::new(
                "0A000",
                "COPY force not null available only in CSV mode",
                Some(entry.span),
            ));
        }
        if let Some(entry) = &opts.force_null {
            return Err(CopyError::new(
                "0A000",
                "COPY force null available only in CSV mode",
                Some(entry.span),
            ));
        }
    }

    // Character / string value constraints.
    if let Some(entry) = &opts.delimiter {
        let bytes = entry.value.value.as_bytes();
        if bytes.len() != 1 || bytes[0] >= 0x80 {
            return Err(CopyError::new(
                "0A000",
                "COPY delimiter must be a single one-byte character",
                Some(entry.value_span),
            ));
        }
        if matches!(bytes[0], b'\r' | b'\n') {
            return Err(CopyError::new(
                "0A000",
                "COPY delimiter cannot be newline or carriage return",
                Some(entry.value_span),
            ));
        }
        if bytes[0] == 0 {
            return Err(CopyError::new(
                "22021",
                "invalid byte sequence for encoding \"UTF8\": 0x00",
                Some(entry.value_span),
            ));
        }
    }
    if let Some(entry) = &opts.quote {
        let bytes = entry.value.value.as_bytes();
        if bytes.len() != 1 || bytes[0] >= 0x80 {
            return Err(CopyError::new(
                "0A000",
                "COPY quote must be a single one-byte character",
                Some(entry.value_span),
            ));
        }
        if matches!(bytes[0], b'\r' | b'\n') {
            return Err(CopyError::new(
                "0A000",
                "COPY quote cannot be newline or carriage return",
                Some(entry.value_span),
            ));
        }
        if bytes[0] == 0 {
            return Err(CopyError::new(
                "22021",
                "invalid byte sequence for encoding \"UTF8\": 0x00",
                Some(entry.value_span),
            ));
        }
    }
    if let Some(entry) = &opts.escape {
        let bytes = entry.value.value.as_bytes();
        if bytes.len() != 1 || bytes[0] >= 0x80 {
            return Err(CopyError::new(
                "0A000",
                "COPY escape must be a single one-byte character",
                Some(entry.value_span),
            ));
        }
        if bytes[0] == 0 {
            return Err(CopyError::new(
                "22021",
                "invalid byte sequence for encoding \"UTF8\": 0x00",
                Some(entry.value_span),
            ));
        }
    }
    if let Some(entry) = &opts.null_string {
        if entry.value.value.contains('\0') {
            return Err(CopyError::new(
                "22021",
                "invalid byte sequence for encoding \"UTF8\": 0x00",
                Some(entry.value_span),
            ));
        }
        if entry.value.value.contains(['\r', '\n']) {
            return Err(CopyError::new(
                "0A000",
                "COPY null representation cannot use newline or carriage return",
                Some(entry.value_span),
            ));
        }
    }
    if let Some(entry) = &opts.default_string
        && entry.value.value.contains(['\r', '\n'])
    {
        return Err(CopyError::new(
            "0A000",
            "COPY default representation cannot use newline or carriage return",
            Some(entry.value_span),
        ));
    }

    if format == CopyFormat::Text {
        let delim = opts.effective_delimiter();
        if matches!(delim, b'\\' | b'.' | b'a'..=b'z' | b'0'..=b'9') {
            let span = opts
                .delimiter
                .as_ref()
                .map(|entry| entry.value_span)
                .unwrap_or(stmt.span);
            return Err(CopyError::new(
                "22023",
                format!("COPY delimiter cannot be \"{}\"", delim as char),
                Some(span),
            ));
        }
        let null_str = opts.effective_null();
        if null_str.as_bytes().contains(&delim) {
            let span = opts
                .null_string
                .as_ref()
                .map(|entry| entry.value_span)
                .or_else(|| opts.delimiter.as_ref().map(|entry| entry.value_span))
                .unwrap_or(stmt.span);
            return Err(CopyError::new(
                "22023",
                "COPY delimiter character must not appear in the NULL specification",
                Some(span),
            ));
        }
    }

    if format == CopyFormat::Csv {
        let delim = opts.effective_delimiter();
        let quote = opts.effective_quote();
        if delim == quote {
            let span = opts
                .quote
                .as_ref()
                .map(|entry| entry.value_span)
                .or_else(|| opts.delimiter.as_ref().map(|entry| entry.value_span))
                .unwrap_or(stmt.span);
            return Err(CopyError::new(
                "0A000",
                "COPY delimiter and quote must be different",
                Some(span),
            ));
        }
        let null_str = opts.effective_null();
        if null_str.as_bytes().contains(&delim) || null_str.as_bytes().contains(&quote) {
            let span = opts
                .null_string
                .as_ref()
                .map(|entry| entry.value_span)
                .unwrap_or(stmt.span);
            return Err(CopyError::new(
                "0A000",
                "COPY null representation cannot contain delimiter or quote in CSV mode",
                Some(span),
            ));
        }
    }

    if let Some(entry) = &opts.reject_limit
        && opts.effective_on_error() != CopyOnError::Ignore
    {
        return Err(CopyError::new(
            "22023",
            "REJECT_LIMIT requires ON_ERROR to be set to IGNORE",
            Some(entry.span),
        ));
    }

    if let Some(entry) = &opts.encoding {
        validate_copy_encoding(&entry.value.value, Some(entry.value_span))?;
    }

    Ok(())
}

/// A single non-empty top-level statement sliced from a multi-statement Simple
/// Query string containing at least one `COPY` or `START_REPLICATION` directive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CopySplitStatement<'a> {
    pub(crate) text: &'a str,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

fn parse_dollar_quote_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut i = start + 1;
    if bytes.get(i) == Some(&b'$') {
        return Some(i + 1);
    }
    let first = *bytes.get(i)?;
    if !(first.is_ascii_alphabetic() || first == b'_' || first >= 128) {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' {
            return Some(i + 1);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_' || b >= 128) {
            return None;
        }
        i += 1;
    }
    None
}

/// Split a Simple Query string containing at least two non-empty top-level
/// statements where at least one statement begins with `COPY` or
/// `START_REPLICATION`. Semicolons inside string literals, escape strings,
/// quoted identifiers, dollar-quoted strings, comments, or parentheses never
/// act as statement separators; empty / comment-only segments between `;` are
/// skipped. Returns `Ok(None)` for ordinary non-COPY SQL or single-statement
/// COPY queries so existing paths remain unchanged.
pub(crate) fn split_copy_multi_statements(
    sql: &str,
) -> Result<Option<Vec<CopySplitStatement<'_>>>, CopyError> {
    if !sql.contains(';') {
        return Ok(None);
    }
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut open_stack = Vec::new();
    let mut statements = Vec::new();
    let mut stmt_start: Option<usize> = None;
    let mut stmt_end = 0usize;
    let mut stmt_has_first_token = false;
    let mut has_copy_or_replication = false;

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            let comment_start = i;
            i += 2;
            let mut comment_depth = 1usize;
            while i < bytes.len() && comment_depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth != 0 {
                if has_copy_or_replication {
                    return Err(CopyError::new(
                        "42601",
                        "unterminated SQL comment",
                        Some(SourceSpan::new(comment_start, bytes.len())),
                    ));
                }
                return Ok(None);
            }
            continue;
        }
        if bytes[i] == b';' && depth == 0 {
            if let Some(start) = stmt_start.take() {
                statements.push(CopySplitStatement {
                    text: &sql[start..stmt_end],
                    start,
                    end: stmt_end,
                });
            }
            stmt_has_first_token = false;
            i += 1;
            continue;
        }

        let token_start = i;
        if let Some(tag_end) = parse_dollar_quote_tag(bytes, i) {
            let tag = &bytes[i..tag_end];
            i = tag_end;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i..].starts_with(tag) {
                    i += tag.len();
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                if has_copy_or_replication {
                    return Err(CopyError::new(
                        "42601",
                        "unterminated dollar-quoted string",
                        Some(SourceSpan::new(token_start, bytes.len())),
                    ));
                }
                return Ok(None);
            }
            stmt_start.get_or_insert(token_start);
            stmt_end = i;
            stmt_has_first_token = true;
            continue;
        }

        if matches!(bytes[i], b'e' | b'E')
            && bytes.get(i + 1) == Some(&b'\'')
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'_' | b'$')
                    || bytes[i - 1] >= 128))
        {
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i >= bytes.len() {
                        break;
                    }
                    let ch = sql[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                if has_copy_or_replication {
                    return Err(CopyError::new(
                        "42601",
                        "unterminated quoted string",
                        Some(SourceSpan::new(token_start, bytes.len())),
                    ));
                }
                return Ok(None);
            }
            stmt_start.get_or_insert(token_start);
            stmt_end = i;
            stmt_has_first_token = true;
            continue;
        }

        if matches!(bytes[i], b'\'' | b'"' | b'`') {
            let delim = bytes[i];
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == delim {
                    if bytes.get(i + 1) == Some(&delim) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                if has_copy_or_replication {
                    let message = if delim == b'\'' {
                        "unterminated quoted string"
                    } else {
                        "unterminated quoted identifier"
                    };
                    return Err(CopyError::new(
                        "42601",
                        message,
                        Some(SourceSpan::new(token_start, bytes.len())),
                    ));
                }
                return Ok(None);
            }
            stmt_start.get_or_insert(token_start);
            stmt_end = i;
            stmt_has_first_token = true;
            continue;
        }

        if bytes[i] == b'(' {
            depth += 1;
            if depth > MAX_COPY_DEPTH {
                if has_copy_or_replication {
                    return Err(CopyError::new(
                        "54001",
                        "PG COPY SQL nesting exceeds 128 levels",
                        Some(SourceSpan::new(token_start, i + 1)),
                    ));
                }
                return Ok(None);
            }
            open_stack.push(token_start);
            i += 1;
            stmt_start.get_or_insert(token_start);
            stmt_end = i;
            stmt_has_first_token = true;
            continue;
        }

        if bytes[i] == b')' {
            let Some(next_depth) = depth.checked_sub(1) else {
                if has_copy_or_replication {
                    return Err(CopyError::new(
                        "42601",
                        "unmatched SQL parenthesis",
                        Some(SourceSpan::new(token_start, i + 1)),
                    ));
                }
                return Ok(None);
            };
            depth = next_depth;
            open_stack.pop();
            i += 1;
            stmt_start.get_or_insert(token_start);
            stmt_end = i;
            stmt_has_first_token = true;
            continue;
        }

        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] >= 128 {
            let ch = sql[i..].chars().next().unwrap();
            i += ch.len_utf8();
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'_' | b'$')
                    || bytes[i] >= 128)
            {
                let ch = sql[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            if !stmt_has_first_token {
                let word = &sql[token_start..i];
                if word.eq_ignore_ascii_case("copy")
                    || word.eq_ignore_ascii_case("start_replication")
                {
                    has_copy_or_replication = true;
                }
                stmt_has_first_token = true;
            }
            stmt_start.get_or_insert(token_start);
            stmt_end = i;
            continue;
        }

        i += 1;
        stmt_start.get_or_insert(token_start);
        stmt_end = i;
        stmt_has_first_token = true;
    }

    if depth != 0 {
        if has_copy_or_replication {
            let open = open_stack.pop().unwrap_or(bytes.len());
            return Err(CopyError::new(
                "42601",
                "unclosed SQL parenthesis",
                Some(SourceSpan::new(open, bytes.len())),
            ));
        }
        return Ok(None);
    }

    if let Some(start) = stmt_start.take() {
        statements.push(CopySplitStatement {
            text: &sql[start..stmt_end],
            start,
            end: stmt_end,
        });
    }

    if !has_copy_or_replication || statements.len() < 2 {
        return Ok(None);
    }
    if sql.len() > MAX_COPY_SQL_LENGTH {
        return Err(CopyError::new(
            "54000",
            "PG COPY SQL exceeds the 1 MiB limit",
            Some(SourceSpan::new(0, 0)),
        ));
    }

    Ok(Some(statements))
}

/// Detect a `COPY` or `START_REPLICATION` statement appearing after a top-level
/// `;` in a multi-statement SQL string (ignoring quotes, comments, and parens).
fn find_embedded_copy_or_replication(
    sql: &str,
) -> Option<(&'static str, &'static str, SourceSpan)> {
    if !sql.contains(';') {
        return None;
    }
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut after_semicolon = false;

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            i += 2;
            let mut comment_depth = 1usize;
            while i < bytes.len() && comment_depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth > 0 {
                return None;
            }
            continue;
        }
        if let Some(tag_end) = parse_dollar_quote_tag(bytes, i) {
            let tag = &bytes[i..tag_end];
            i = tag_end;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i..].starts_with(tag) {
                    i += tag.len();
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return None;
            }
            after_semicolon = false;
            continue;
        }
        if matches!(bytes[i], b'\'' | b'"') {
            let delim = bytes[i];
            let escape_str = delim == b'\''
                && i > 0
                && matches!(bytes[i - 1], b'e' | b'E')
                && (i == 1
                    || !(bytes[i - 2].is_ascii_alphanumeric()
                        || matches!(bytes[i - 2], b'_' | b'$')));
            i += 1;
            while i < bytes.len() {
                if escape_str && bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == delim {
                    if bytes.get(i + 1) == Some(&delim) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            after_semicolon = false;
            continue;
        }
        if bytes[i] == b'(' {
            depth += 1;
            after_semicolon = false;
            i += 1;
            continue;
        }
        if bytes[i] == b')' {
            depth = depth.saturating_sub(1);
            after_semicolon = false;
            i += 1;
            continue;
        }
        if bytes[i] == b';' {
            if depth == 0 {
                after_semicolon = true;
            }
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$'))
            {
                i += 1;
            }
            if after_semicolon && depth == 0 {
                let word = &sql[start..i];
                if word.eq_ignore_ascii_case("copy") {
                    return Some((
                        "42601",
                        "cannot insert multiple commands into a prepared statement",
                        SourceSpan::new(start, i),
                    ));
                }
                if word.eq_ignore_ascii_case("start_replication") {
                    return Some((
                        "0A000",
                        "multiple statements with START_REPLICATION are not supported",
                        SourceSpan::new(start, i),
                    ));
                }
            }
            after_semicolon = false;
            continue;
        }
        after_semicolon = false;
        i += 1;
    }
    None
}

/// Parse a PostgreSQL `COPY` or `START_REPLICATION` directive, returning `Ok(None)`
/// for ordinary non-COPY SQL. Syntax, duplicate options, and direction/format rules
/// are validated before returning.
pub(crate) fn parse_copy_directive(sql: &str) -> Result<Option<CopyDirective>, CopyError> {
    if !starts_with_copy_or_replication(sql) {
        if let Some((state, message, span)) = find_embedded_copy_or_replication(sql) {
            return Err(CopyError::new(state, message, Some(span)));
        }
        return Ok(None);
    }
    let tokens = lex_copy_sql(sql)?;
    let mut parser = Parser::new(sql, tokens);
    parser.parse_directive()
}

/// Enforce pre-execution rejection boundaries: server files, PROGRAM,
/// START_REPLICATION / CopyBoth, DML/RETURNING query sources, and un-opened
/// advanced COPY options are rejected before touching files, processes, or wire G/H/W.
pub(crate) fn validate_copy_rejection_boundaries(
    directive: &CopyDirective,
) -> Result<&CopyStatement, CopyError> {
    let stmt = match directive {
        CopyDirective::StartReplication { span } => {
            return Err(CopyError::new(
                "0A000",
                "START_REPLICATION and CopyBoth replication protocol are not supported",
                Some(*span),
            ));
        }
        CopyDirective::Copy(stmt) => stmt,
    };

    match &stmt.target {
        CopyTarget::File(lit) => {
            return Err(CopyError::new(
                "0A000",
                "COPY to/from server files is not supported",
                Some(lit.span),
            ));
        }
        CopyTarget::Program(lit) => {
            return Err(CopyError::new(
                "0A000",
                "COPY PROGRAM is not supported",
                Some(lit.span),
            ));
        }
        CopyTarget::Stdin(_) | CopyTarget::Stdout(_) => {}
    }

    if let CopySource::Query {
        kind: CopyQueryKind::DmlReturning,
        span,
        ..
    } = &stmt.source
    {
        return Err(CopyError::new(
            "0A000",
            "COPY with DML/RETURNING query is not supported",
            Some(*span),
        ));
    }

    if let Some(where_clause) = &stmt.where_clause {
        return Err(CopyError::new(
            "0A000",
            "COPY WHERE is not supported",
            Some(where_clause.span),
        ));
    }
    if let Some(entry) = &stmt.options.freeze {
        return Err(CopyError::new(
            "0A000",
            "COPY FREEZE is not supported",
            Some(entry.span),
        ));
    }
    if let Some(entry) = &stmt.options.default_string {
        return Err(CopyError::new(
            "0A000",
            "COPY DEFAULT is not supported",
            Some(entry.span),
        ));
    }
    if let Some(entry) = &stmt.options.on_error
        && entry.value == CopyOnError::Ignore
    {
        return Err(CopyError::new(
            "0A000",
            "COPY ON_ERROR ignore is not supported",
            Some(entry.span),
        ));
    }
    if let Some(entry) = &stmt.options.reject_limit {
        return Err(CopyError::new(
            "0A000",
            "COPY REJECT_LIMIT is not supported",
            Some(entry.span),
        ));
    }
    if let Some(entry) = &stmt.options.log_verbosity {
        return Err(CopyError::new(
            "0A000",
            "COPY LOG_VERBOSITY is not supported",
            Some(entry.span),
        ));
    }
    if let Some(entry) = &stmt.options.force_not_null {
        return Err(CopyError::new(
            "0A000",
            "COPY FORCE_NOT_NULL is not supported",
            Some(entry.span),
        ));
    }
    if let Some(entry) = &stmt.options.force_null {
        return Err(CopyError::new(
            "0A000",
            "COPY FORCE_NULL is not supported",
            Some(entry.span),
        ));
    }

    Ok(stmt)
}

/// Phase-1 execution gate: validates rejection boundaries and declines data
/// transfer without emitting CopyInResponse (`G`), CopyOutResponse (`H`), or
/// CopyBothResponse (`W`).
pub(crate) fn reject_copy_execution(directive: &CopyDirective) -> Result<(), CopyError> {
    let stmt = validate_copy_rejection_boundaries(directive)?;
    Err(CopyError::new(
        "0A000",
        "PostgreSQL COPY data transfer is not supported yet",
        Some(stmt.span),
    ))
}

/// Validate whether a parsed COPY directive is opened for COPY IN text, CSV,
/// or binary execution (Simple Query or Extended Query). Un-opened directions/
/// options reject before `G`.
pub(crate) fn validate_copy_in_open(
    directive: &CopyDirective,
) -> Result<&CopyStatement, CopyError> {
    validate_simple_copy_in_open(directive)
}

/// Validate whether a parsed COPY directive is opened for Simple Query COPY IN
/// text, CSV, or binary execution. Un-opened directions/options reject before `G`.
pub(crate) fn validate_simple_copy_in_open(
    directive: &CopyDirective,
) -> Result<&CopyStatement, CopyError> {
    let stmt = validate_copy_rejection_boundaries(directive)?;
    if stmt.direction != CopyDirection::From || !matches!(stmt.target, CopyTarget::Stdin(_)) {
        return Err(CopyError::new(
            "0A000",
            "PostgreSQL COPY TO STDOUT is not supported yet",
            Some(stmt.span),
        ));
    }
    if stmt.options.effective_header() != CopyHeader::Off
        && stmt.options.effective_format() != CopyFormat::Csv
    {
        return Err(CopyError::new(
            "0A000",
            "COPY HEADER is currently supported only in CSV mode",
            Some(
                stmt.options
                    .header
                    .as_ref()
                    .map_or(stmt.span, |entry| entry.span),
            ),
        ));
    }
    Ok(stmt)
}

/// Validate whether a parsed COPY directive is opened for Extended Query COPY
/// execution: COPY IN (text, CSV, binary) or COPY OUT (table or SELECT/VALUES
/// query in text, CSV, or binary format). Un-opened options or DML/RETURNING
/// reject before `G`/`H`.
pub(crate) fn validate_extended_copy_open(
    directive: &CopyDirective,
) -> Result<&CopyStatement, CopyError> {
    validate_simple_copy_open(directive)
}

/// Validate whether a parsed COPY directive is opened for Simple Query COPY
/// execution: COPY IN (text, CSV, binary) or COPY OUT (table or SELECT/VALUES
/// query in text, CSV, or binary format). Un-opened options or DML/RETURNING
/// reject before `G`/`H`.
pub(crate) fn validate_simple_copy_open(
    directive: &CopyDirective,
) -> Result<&CopyStatement, CopyError> {
    let stmt = validate_copy_rejection_boundaries(directive)?;
    match (stmt.direction, &stmt.target) {
        (CopyDirection::From, CopyTarget::Stdin(_)) => {
            if stmt.options.effective_header() != CopyHeader::Off
                && stmt.options.effective_format() != CopyFormat::Csv
            {
                return Err(CopyError::new(
                    "0A000",
                    "COPY HEADER is currently supported only in CSV mode",
                    Some(
                        stmt.options
                            .header
                            .as_ref()
                            .map_or(stmt.span, |entry| entry.span),
                    ),
                ));
            }
            Ok(stmt)
        }
        (CopyDirection::To, CopyTarget::Stdout(_)) => {
            match &stmt.source {
                CopySource::Table { .. }
                | CopySource::Query {
                    kind: CopyQueryKind::Select,
                    ..
                } => {}
                CopySource::Query { span, .. } => {
                    return Err(CopyError::new(
                        "0A000",
                        "COPY with DML/RETURNING query is not supported",
                        Some(*span),
                    ));
                }
            }
            match stmt.options.effective_format() {
                CopyFormat::Text => {
                    if stmt.options.effective_header() != CopyHeader::Off {
                        return Err(CopyError::new(
                            "0A000",
                            "COPY HEADER in text mode is not supported yet",
                            Some(
                                stmt.options
                                    .header
                                    .as_ref()
                                    .map_or(stmt.span, |entry| entry.span),
                            ),
                        ));
                    }
                }
                CopyFormat::Csv | CopyFormat::Binary => {}
            }
            Ok(stmt)
        }
        _ => Err(CopyError::new(
            "0A000",
            "PostgreSQL COPY direction/target combination is not supported",
            Some(stmt.span),
        )),
    }
}

/// Encode PostgreSQL 18 §54.7 `CopyInResponse` (`'G'`) body:
/// `Int8` overall format (0=text/CSV, 1=binary), `Int16` column count `N`,
/// and `N` `Int16` column format codes. Wire length is `L = 7 + 2 * N`.
pub(crate) fn encode_copy_in_response(
    column_count: usize,
    binary: bool,
) -> Result<Vec<u8>, CopyError> {
    let count = i16::try_from(column_count).map_err(|_| {
        CopyError::new(
            "54000",
            "COPY column count exceeds PostgreSQL protocol limit",
            None,
        )
    })?;
    let overall = u8::from(binary);
    let col_format: i16 = if binary { 1 } else { 0 };
    let mut body = Vec::with_capacity(3 + column_count * 2);
    body.push(overall);
    body.extend_from_slice(&count.to_be_bytes());
    for _ in 0..column_count {
        body.extend_from_slice(&col_format.to_be_bytes());
    }
    Ok(body)
}

/// Encode PostgreSQL 18 §54.7 `CopyOutResponse` (`'H'`) body:
/// `Int8` overall format (0=text/CSV, 1=binary), `Int16` column count `N`,
/// and `N` `Int16` column format codes. Wire length is `L = 7 + 2 * N`.
pub(crate) fn encode_copy_out_response(
    column_count: usize,
    binary: bool,
) -> Result<Vec<u8>, CopyError> {
    encode_copy_in_response(column_count, binary)
}

pub(crate) const DEFAULT_MAX_COPY_FRAME_BYTES: usize = MAX_MESSAGE;
pub(crate) const DEFAULT_MAX_COPY_TOTAL_INPUT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_COPY_FIELD_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_COPY_LINE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_COPY_FIELDS: usize = 1_600;
pub(crate) const DEFAULT_MAX_COPY_STAGED_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_COPY_STAGED_ROWS: u64 = 1_000_000;
pub(crate) const DEFAULT_MAX_CONCURRENT_COPY_IN: usize = 64;
pub(crate) const DEFAULT_MAX_GLOBAL_COPY_IN_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const DEFAULT_COPY_IN_IDLE_DURATION: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_COPY_IN_TOTAL_DURATION: Duration = Duration::from_secs(300);
const RETAINED_COPY_LINE_BUF_CAPACITY: usize = 64 * 1024;

/// Frozen PostgreSQL COPY IN cumulative input, cross-`d` field/line, decoder
/// cache, and deadline budget specification (`pg18-lifecycle-task33-v1`).
/// These are local AsterSQL server limits (not universal PostgreSQL protocol
/// constants); every dimension specifies its exact unit, scope, enforcement
/// stage, and symmetric reclaim convergence deadline.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgFrozenCopyInBudgetSpec {
    pub(crate) policy_version: &'static str,
    /// Single `CopyData` (`d`) wire frame length `L` ceiling (bytes, includes
    /// 4-byte length word; per-frame scope, pre-allocation reject + close).
    pub(crate) max_frame_bytes: usize,
    /// Cumulative `CopyData` wire payload bytes per COPY IN stream (bytes,
    /// per-stream scope, pre-allocation reject + fixed-scratch drain).
    pub(crate) max_total_input_bytes: usize,
    /// Single field byte ceiling spanning arbitrary `d` chunks (bytes,
    /// per-field scope, pre-growth reject before buffer push / field alloc).
    pub(crate) max_field_bytes: usize,
    /// Single logical row/line/record byte ceiling spanning arbitrary `d`
    /// chunks (bytes, per-row scope, pre-growth reject before buffer push).
    pub(crate) max_line_bytes: usize,
    /// Maximum columns/fields per COPY IN statement or row (count, pre-`G`
    /// admission and per-row decode reject).
    pub(crate) max_fields: usize,
    /// Tracked staged decoded bytes plus live decoder buffer bytes per COPY IN
    /// stream (bytes, per-stream scope, checked before row staging push).
    pub(crate) max_staged_bytes: usize,
    /// Cumulative staged rows per COPY IN stream (count, per-stream scope).
    pub(crate) max_staged_rows: u64,
    /// Concurrent active COPY IN sessions across the server (count, pre-`G`).
    pub(crate) max_concurrent_copy_in: usize,
    /// Combined staged + live decoder buffer bytes across all active COPY IN
    /// sessions (bytes, global scope).
    pub(crate) max_global_bytes: usize,
    /// Idle wait limit between frontend messages during active COPY IN (ms).
    pub(crate) max_idle_duration_ms: u64,
    /// Total wall-clock input deadline from `G` through `CopyDone` (`c`) (ms,
    /// enforced even under continuous empty-`d` or bytewise trickle feeds).
    pub(crate) max_total_duration_ms: u64,
    /// Maximum convergence deadline for releasing COPY IN admission, decoder,
    /// staging, transaction, socket, context, and worker resources (ms).
    pub(crate) resource_reclaim_deadline_ms: u64,
}

#[allow(dead_code)]
pub(crate) const PG_FROZEN_COPY_IN_BUDGET_SPEC: PgFrozenCopyInBudgetSpec =
    PgFrozenCopyInBudgetSpec {
        policy_version: "pg18-lifecycle-task33-v1",
        max_frame_bytes: DEFAULT_MAX_COPY_FRAME_BYTES,
        max_total_input_bytes: DEFAULT_MAX_COPY_TOTAL_INPUT_BYTES,
        max_field_bytes: DEFAULT_MAX_COPY_FIELD_BYTES,
        max_line_bytes: DEFAULT_MAX_COPY_LINE_BYTES,
        max_fields: DEFAULT_MAX_COPY_FIELDS,
        max_staged_bytes: DEFAULT_MAX_COPY_STAGED_BYTES,
        max_staged_rows: DEFAULT_MAX_COPY_STAGED_ROWS,
        max_concurrent_copy_in: DEFAULT_MAX_CONCURRENT_COPY_IN,
        max_global_bytes: DEFAULT_MAX_GLOBAL_COPY_IN_BYTES,
        max_idle_duration_ms: 30_000,
        max_total_duration_ms: 300_000,
        resource_reclaim_deadline_ms:
            crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.resource_reclaim_deadline_ms,
    };

/// Frozen AsterSQL server-side resource budget policy for COPY IN admission
/// and streaming. These are local AsterSQL server limits (not universal
/// PostgreSQL protocol constants); each dimension is enforced before heap
/// allocation or staging growth and released symmetrically on every exit path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CopyInBudget {
    /// Maximum single `CopyData` (`d`) wire frame length `L` (includes 4-byte
    /// length word, excludes 1-byte tag). Enforced before body allocation.
    pub(crate) max_frame_bytes: usize,
    /// Maximum cumulative `CopyData` payload bytes accepted across a single
    /// COPY IN stream. Enforced before body allocation.
    pub(crate) max_total_input_bytes: usize,
    /// Maximum single field byte length spanning arbitrary `CopyData` (`d`)
    /// chunks (text/CSV raw field bytes between delimiters, or binary field
    /// payload length before allocation).
    pub(crate) max_field_bytes: usize,
    /// Maximum single logical row/line/record byte length (text line buffer,
    /// CSV record buffer, or binary tuple payload bytes).
    pub(crate) max_line_bytes: usize,
    /// Maximum column/field count per COPY IN statement or input row.
    pub(crate) max_fields: usize,
    /// Maximum tracked staged memory bytes (staged decoded field payloads plus
    /// live decoder working buffer) per COPY IN stream.
    pub(crate) max_staged_bytes: usize,
    /// Maximum cumulative staged rows per COPY IN stream.
    pub(crate) max_staged_rows: u64,
    /// Maximum concurrent active COPY IN sessions admitted on this server.
    pub(crate) max_concurrent_copy_in: usize,
    /// Maximum combined staged + live decoder buffer bytes across all active
    /// COPY IN sessions on this server.
    pub(crate) max_global_bytes: usize,
    /// Maximum idle wait time between client messages during active COPY IN.
    pub(crate) max_idle_duration: Duration,
    /// Maximum total wall-clock duration from `G` until `CopyDone` (`c`).
    pub(crate) max_total_duration: Duration,
}

impl Default for CopyInBudget {
    fn default() -> Self {
        Self {
            max_frame_bytes: DEFAULT_MAX_COPY_FRAME_BYTES,
            max_total_input_bytes: DEFAULT_MAX_COPY_TOTAL_INPUT_BYTES,
            max_field_bytes: DEFAULT_MAX_COPY_FIELD_BYTES,
            max_line_bytes: DEFAULT_MAX_COPY_LINE_BYTES,
            max_fields: DEFAULT_MAX_COPY_FIELDS,
            max_staged_bytes: DEFAULT_MAX_COPY_STAGED_BYTES,
            max_staged_rows: DEFAULT_MAX_COPY_STAGED_ROWS,
            max_concurrent_copy_in: DEFAULT_MAX_CONCURRENT_COPY_IN,
            max_global_bytes: DEFAULT_MAX_GLOBAL_COPY_IN_BYTES,
            max_idle_duration: DEFAULT_COPY_IN_IDLE_DURATION,
            max_total_duration: DEFAULT_COPY_IN_TOTAL_DURATION,
        }
    }
}

/// Point-in-time snapshot of server-wide COPY IN resource accounting.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyInAccountingSnapshot {
    pub(crate) active_sessions: usize,
    pub(crate) active_staged_bytes: usize,
    pub(crate) active_decoder_bytes: usize,
    pub(crate) active_staged_rows: u64,
    pub(crate) active_input_bytes: usize,
    pub(crate) peak_sessions: usize,
    pub(crate) peak_staged_bytes: usize,
    pub(crate) peak_decoder_bytes: usize,
    pub(crate) peak_staged_rows: u64,
    pub(crate) peak_input_bytes: usize,
    pub(crate) admitted_total: u64,
    pub(crate) rejected_total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyInBudgetError {
    TooManyConcurrent,
    TotalInputBytesExceeded,
    StagedMemoryExceeded,
    GlobalMemoryExceeded,
    StagedRowsExceeded,
}

impl CopyInBudgetError {
    pub(crate) fn sqlstate(self) -> &'static str {
        match self {
            Self::TooManyConcurrent => "53300",
            Self::StagedMemoryExceeded | Self::GlobalMemoryExceeded => "53200",
            Self::TotalInputBytesExceeded | Self::StagedRowsExceeded => "54000",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::TooManyConcurrent => "too many concurrent COPY IN operations",
            Self::TotalInputBytesExceeded => "COPY input exceeds maximum allowed total bytes",
            Self::StagedMemoryExceeded => "COPY IN staged memory budget exceeded",
            Self::GlobalMemoryExceeded => "global COPY IN memory budget exceeded",
            Self::StagedRowsExceeded => "COPY IN staged row count exceeds maximum allowed limit",
        }
    }
}

struct CopyInResourceState {
    budget: CopyInBudget,
    active_sessions: usize,
    active_staged_bytes: usize,
    active_decoder_bytes: usize,
    active_staged_rows: u64,
    active_input_bytes: usize,
    peak_sessions: usize,
    peak_staged_bytes: usize,
    peak_decoder_bytes: usize,
    peak_staged_rows: u64,
    peak_input_bytes: usize,
    admitted_total: u64,
    rejected_total: u64,
}

/// Server-scoped admission controller and symmetric resource accountant for
/// active COPY IN transfers.
pub(crate) struct CopyInResourceTracker {
    state: Mutex<CopyInResourceState>,
}

impl Default for CopyInResourceTracker {
    fn default() -> Self {
        Self::new(CopyInBudget::default())
    }
}

impl CopyInResourceTracker {
    pub(crate) fn new(budget: CopyInBudget) -> Self {
        Self {
            state: Mutex::new(CopyInResourceState {
                budget,
                active_sessions: 0,
                active_staged_bytes: 0,
                active_decoder_bytes: 0,
                active_staged_rows: 0,
                active_input_bytes: 0,
                peak_sessions: 0,
                peak_staged_bytes: 0,
                peak_decoder_bytes: 0,
                peak_staged_rows: 0,
                peak_input_bytes: 0,
                admitted_total: 0,
                rejected_total: 0,
            }),
        }
    }

    pub(crate) fn budget(&self) -> CopyInBudget {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .budget
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> CopyInAccountingSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        CopyInAccountingSnapshot {
            active_sessions: state.active_sessions,
            active_staged_bytes: state.active_staged_bytes,
            active_decoder_bytes: state.active_decoder_bytes,
            active_staged_rows: state.active_staged_rows,
            active_input_bytes: state.active_input_bytes,
            peak_sessions: state.peak_sessions,
            peak_staged_bytes: state.peak_staged_bytes,
            peak_decoder_bytes: state.peak_decoder_bytes,
            peak_staged_rows: state.peak_staged_rows,
            peak_input_bytes: state.peak_input_bytes,
            admitted_total: state.admitted_total,
            rejected_total: state.rejected_total,
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_peaks_for_test(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_sessions = state.active_sessions;
        state.peak_staged_bytes = state.active_staged_bytes;
        state.peak_decoder_bytes = state.active_decoder_bytes;
        state.peak_staged_rows = state.active_staged_rows;
        state.peak_input_bytes = state.active_input_bytes;
    }

    pub(crate) fn record_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.rejected_total = state.rejected_total.saturating_add(1);
    }

    pub(crate) fn try_admit(
        self: &Arc<Self>,
        budget: CopyInBudget,
    ) -> Result<CopyInAdmissionGuard, CopyInBudgetError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active_sessions >= budget.max_concurrent_copy_in {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::TooManyConcurrent);
        }
        state.active_sessions += 1;
        state.peak_sessions = state.peak_sessions.max(state.active_sessions);
        state.admitted_total = state.admitted_total.saturating_add(1);
        Ok(CopyInAdmissionGuard {
            tracker: Arc::clone(self),
            budget,
            released: false,
            held_input_bytes: 0,
            held_staged_bytes: 0,
            held_decoder_bytes: 0,
            held_staged_rows: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn install_budget_for_test(
        self: &Arc<Self>,
        budget: CopyInBudget,
    ) -> CopyInBudgetGuard {
        let previous = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut state.budget, budget)
        };
        CopyInBudgetGuard {
            tracker: Arc::clone(self),
            previous,
        }
    }
}

#[cfg(test)]
pub(crate) struct CopyInBudgetGuard {
    tracker: Arc<CopyInResourceTracker>,
    previous: CopyInBudget,
}

#[cfg(test)]
impl Drop for CopyInBudgetGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.budget = self.previous;
    }
}

/// RAII resource lease for an admitted COPY IN transfer. Every byte and row
/// reservation is released symmetrically on completion, error, cancellation,
/// disconnect, or server shutdown.
pub(crate) struct CopyInAdmissionGuard {
    tracker: Arc<CopyInResourceTracker>,
    budget: CopyInBudget,
    released: bool,
    held_input_bytes: usize,
    held_staged_bytes: usize,
    held_decoder_bytes: usize,
    held_staged_rows: u64,
}

impl CopyInAdmissionGuard {
    pub(crate) fn budget(&self) -> CopyInBudget {
        self.budget
    }

    pub(crate) fn record_rejection(&self) {
        self.tracker.record_rejection();
    }

    /// Reserve cumulative `CopyData` wire payload bytes before allocating the
    /// frame buffer.
    pub(crate) fn reserve_input_bytes(&mut self, added_bytes: usize) -> Result<(), CopyInBudgetError> {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(next_input) = self.held_input_bytes.checked_add(added_bytes) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::TotalInputBytesExceeded);
        };
        if next_input > self.budget.max_total_input_bytes {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::TotalInputBytesExceeded);
        }
        self.held_input_bytes = next_input;
        state.active_input_bytes = state.active_input_bytes.saturating_add(added_bytes);
        state.peak_input_bytes = state.peak_input_bytes.max(state.active_input_bytes);
        Ok(())
    }

    /// Atomically reconcile this session's live decoder buffer bytes, newly
    /// staged decoded field bytes, and newly staged row count against both
    /// per-session and server-wide COPY IN budgets.
    pub(crate) fn update_memory_and_rows(
        &mut self,
        new_decoder_bytes: usize,
        added_staged_bytes: usize,
        added_rows: u64,
    ) -> Result<(), CopyInBudgetError> {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(next_rows) = self.held_staged_rows.checked_add(added_rows) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::StagedRowsExceeded);
        };
        if next_rows > self.budget.max_staged_rows {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::StagedRowsExceeded);
        }
        let Some(next_staged_bytes) = self.held_staged_bytes.checked_add(added_staged_bytes) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::StagedMemoryExceeded);
        };
        let Some(next_session_mem) = next_staged_bytes.checked_add(new_decoder_bytes) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::StagedMemoryExceeded);
        };
        if next_session_mem > self.budget.max_staged_bytes {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::StagedMemoryExceeded);
        }
        let old_session_mem = self.held_staged_bytes.saturating_add(self.held_decoder_bytes);
        let base_global_mem = state.active_staged_bytes.saturating_sub(old_session_mem);
        let Some(next_global_mem) = base_global_mem.checked_add(next_session_mem) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::GlobalMemoryExceeded);
        };
        if next_global_mem > self.budget.max_global_bytes {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyInBudgetError::GlobalMemoryExceeded);
        }
        state.active_staged_bytes = next_global_mem;
        state.peak_staged_bytes = state.peak_staged_bytes.max(next_global_mem);
        state.active_decoder_bytes = state
            .active_decoder_bytes
            .saturating_sub(self.held_decoder_bytes)
            .saturating_add(new_decoder_bytes);
        state.peak_decoder_bytes = state.peak_decoder_bytes.max(state.active_decoder_bytes);
        state.active_staged_rows = state
            .active_staged_rows
            .saturating_sub(self.held_staged_rows)
            .saturating_add(next_rows);
        state.peak_staged_rows = state.peak_staged_rows.max(state.active_staged_rows);
        self.held_staged_bytes = next_staged_bytes;
        self.held_decoder_bytes = new_decoder_bytes;
        self.held_staged_rows = next_rows;
        Ok(())
    }

    pub(crate) fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held_mem = self.held_staged_bytes.saturating_add(self.held_decoder_bytes);
        debug_assert!(state.active_sessions >= 1);
        debug_assert!(state.active_staged_bytes >= held_mem);
        debug_assert!(state.active_decoder_bytes >= self.held_decoder_bytes);
        debug_assert!(state.active_staged_rows >= self.held_staged_rows);
        debug_assert!(state.active_input_bytes >= self.held_input_bytes);
        state.active_sessions = state.active_sessions.saturating_sub(1);
        state.active_staged_bytes = state.active_staged_bytes.saturating_sub(held_mem);
        state.active_decoder_bytes = state
            .active_decoder_bytes
            .saturating_sub(self.held_decoder_bytes);
        state.active_staged_rows = state
            .active_staged_rows
            .saturating_sub(self.held_staged_rows);
        state.active_input_bytes = state
            .active_input_bytes
            .saturating_sub(self.held_input_bytes);
        self.held_input_bytes = 0;
        self.held_staged_bytes = 0;
        self.held_decoder_bytes = 0;
        self.held_staged_rows = 0;
    }
}

impl Drop for CopyInAdmissionGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Incremental PostgreSQL 18 text-format COPY IN stream decoder.
/// Preserves bounded line, escape, CR/LF, and multi-byte UTF-8 state across
/// arbitrary `CopyData` (`d`) packet boundaries.
pub(crate) struct CopyTextDecoder {
    delimiter: u8,
    null_bytes: Vec<u8>,
    columns: Vec<String>,
    encoding: CopyEncoding,
    line_buf: Vec<u8>,
    max_field_bytes: usize,
    current_field_bytes: usize,
    max_line_bytes: usize,
    max_fields: usize,
    in_escape: bool,
    pending_cr: bool,
    eof_marker_seen: bool,
}

impl CopyTextDecoder {
    pub(crate) fn new(delimiter: u8, null_bytes: Vec<u8>, columns: Vec<String>) -> Self {
        Self::with_max_line_bytes(
            delimiter,
            null_bytes,
            columns,
            DEFAULT_MAX_COPY_LINE_BYTES,
        )
    }

    pub(crate) fn with_max_line_bytes(
        delimiter: u8,
        null_bytes: Vec<u8>,
        columns: Vec<String>,
        max_line_bytes: usize,
    ) -> Self {
        Self {
            delimiter,
            null_bytes,
            columns,
            encoding: CopyEncoding::Utf8,
            line_buf: Vec::new(),
            max_field_bytes: DEFAULT_MAX_COPY_FIELD_BYTES,
            current_field_bytes: 0,
            max_line_bytes,
            max_fields: DEFAULT_MAX_COPY_FIELDS,
            in_escape: false,
            pending_cr: false,
            eof_marker_seen: false,
        }
    }

    pub(crate) fn with_max_field_bytes(mut self, max_field_bytes: usize) -> Self {
        self.max_field_bytes = max_field_bytes;
        self
    }

    pub(crate) fn with_max_fields(mut self, max_fields: usize) -> Self {
        self.max_fields = max_fields;
        self
    }

    pub(crate) fn with_encoding(mut self, encoding: CopyEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    #[cfg(test)]
    pub(crate) fn encoding(&self) -> CopyEncoding {
        self.encoding
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.line_buf.len()
    }

    pub(crate) fn eof_marker_seen(&self) -> bool {
        self.eof_marker_seen
    }

    fn push_line_byte(&mut self, byte: u8) -> Result<(), CopyError> {
        if self.line_buf.len() >= self.max_line_bytes {
            return Err(CopyError::new(
                "54000",
                "COPY input line exceeds maximum allowed length",
                None,
            ));
        }
        self.line_buf.push(byte);
        Ok(())
    }

    fn push_field_byte(&mut self, byte: u8) -> Result<(), CopyError> {
        if self.current_field_bytes >= self.max_field_bytes {
            return Err(CopyError::new(
                "54000",
                "COPY input field exceeds maximum allowed length",
                None,
            ));
        }
        self.push_line_byte(byte)?;
        self.current_field_bytes += 1;
        Ok(())
    }

    /// Feed a `CopyData` payload chunk and return all complete decoded rows.
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Vec<Option<String>>>, CopyError> {
        let mut rows = Vec::new();
        for &byte in chunk {
            if self.eof_marker_seen {
                continue;
            }
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if self.in_escape {
                self.in_escape = false;
                if byte == 0 {
                    return Err(CopyError::new(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\": 0x00",
                        None,
                    ));
                }
                // PostgreSQL 18 text COPY accepts backslash-escaped literal LF/CR
                // (`\<LF>`, `\<CR>`) as data bytes without ending the row.
                self.push_field_byte(byte)?;
                continue;
            }
            match byte {
                0 => {
                    return Err(CopyError::new(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\": 0x00",
                        None,
                    ));
                }
                b'\\' => {
                    self.in_escape = true;
                    self.push_field_byte(b'\\')?;
                }
                b'\n' => {
                    if let Some(row) = self.complete_line()? {
                        rows.push(row);
                    }
                }
                b'\r' => {
                    self.pending_cr = true;
                    if let Some(row) = self.complete_line()? {
                        rows.push(row);
                    }
                }
                other if other == self.delimiter => {
                    self.current_field_bytes = 0;
                    self.push_line_byte(other)?;
                }
                other => {
                    self.push_field_byte(other)?;
                }
            }
        }
        Ok(rows)
    }

    /// Flush any final non-newline-terminated row when `CopyDone` arrives.
    pub(crate) fn finish(&mut self) -> Result<Option<Vec<Option<String>>>, CopyError> {
        if self.eof_marker_seen {
            self.line_buf.clear();
            self.current_field_bytes = 0;
            self.in_escape = false;
            self.pending_cr = false;
            return Ok(None);
        }
        if self.in_escape {
            return Err(CopyError::new("22P04", "end-of-copy marker corrupt", None));
        }
        if self.line_buf.is_empty() {
            return Ok(None);
        }
        self.complete_line()
    }

    fn complete_line(&mut self) -> Result<Option<Vec<Option<String>>>, CopyError> {
        let result = self.decode_line_bytes();
        self.line_buf.clear();
        self.current_field_bytes = 0;
        if self.line_buf.capacity() > RETAINED_COPY_LINE_BUF_CAPACITY {
            self.line_buf.shrink_to(RETAINED_COPY_LINE_BUF_CAPACITY);
        }
        result
    }

    fn decode_line_bytes(&mut self) -> Result<Option<Vec<Option<String>>>, CopyError> {
        let raw_line = self.line_buf.as_slice();
        match self.encoding {
            CopyEncoding::Utf8 => {
                if std::str::from_utf8(raw_line).is_err() {
                    return Err(CopyError::new(
                        "22021",
                        format!(
                            "invalid byte sequence for encoding \"{}\"",
                            self.encoding.name()
                        ),
                        None,
                    ));
                }
            }
        }
        if raw_line == b"\\." {
            self.eof_marker_seen = true;
            return Ok(None);
        }
        if raw_line.starts_with(b"\\.") {
            return Err(CopyError::new("22P04", "end-of-copy marker corrupt", None));
        }
        let expected = self.columns.len();
        let mut fields = Vec::with_capacity(expected);
        let mut field_start = 0usize;
        let mut i = 0usize;
        while i <= raw_line.len() {
            let at_end = i == raw_line.len();
            if !at_end && raw_line[i] == b'\\' {
                if i + 1 >= raw_line.len() {
                    return Err(CopyError::new("22P04", "end-of-copy marker corrupt", None));
                }
                i = advance_text_escape(raw_line, i);
                continue;
            }
            if at_end || raw_line[i] == self.delimiter {
                if fields.len() >= self.max_fields {
                    return Err(CopyError::new(
                        "54000",
                        "COPY input row field count exceeds maximum allowed field count",
                        None,
                    ));
                }
                if fields.len() >= expected {
                    return Err(CopyError::new(
                        "22P04",
                        "extra data after last expected column",
                        None,
                    ));
                }
                let raw_field = &raw_line[field_start..i];
                let decoded = if raw_field == self.null_bytes.as_slice() {
                    None
                } else {
                    Some(unescape_copy_text_field(raw_field)?)
                };
                fields.push(decoded);
                field_start = i + 1;
                if at_end {
                    break;
                }
            }
            i += 1;
        }
        if fields.len() < expected {
            let missing_col = &self.columns[fields.len()];
            return Err(CopyError::new(
                "22P04",
                format!("missing data for column \"{missing_col}\""),
                None,
            ));
        }
        Ok(Some(fields))
    }
}

fn advance_text_escape(raw: &[u8], backslash_idx: usize) -> usize {
    let mut i = backslash_idx + 1;
    debug_assert!(i < raw.len());
    match raw[i] {
        b'0'..=b'7' => {
            let mut digits = 0usize;
            while i < raw.len() && digits < 3 && (b'0'..=b'7').contains(&raw[i]) {
                i += 1;
                digits += 1;
            }
            i
        }
        b'x' => {
            if i + 1 < raw.len() && raw[i + 1].is_ascii_hexdigit() {
                i += 1;
                let mut digits = 0usize;
                while i < raw.len() && digits < 2 && raw[i].is_ascii_hexdigit() {
                    i += 1;
                    digits += 1;
                }
                i
            } else {
                i + 1
            }
        }
        _ => i + 1,
    }
}

fn unescape_copy_text_field(raw: &[u8]) -> Result<String, CopyError> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] != b'\\' {
            if raw[i] == 0 {
                return Err(CopyError::new(
                    "22021",
                    "invalid byte sequence for encoding \"UTF8\": 0x00",
                    None,
                ));
            }
            out.push(raw[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= raw.len() {
            return Err(CopyError::new("22P04", "end-of-copy marker corrupt", None));
        }
        match raw[i] {
            b'b' => {
                out.push(0x08);
                i += 1;
            }
            b'f' => {
                out.push(0x0c);
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'v' => {
                out.push(0x0b);
                i += 1;
            }
            b'0'..=b'7' => {
                let mut val = 0u16;
                let mut digits = 0usize;
                while i < raw.len() && digits < 3 && (b'0'..=b'7').contains(&raw[i]) {
                    val = (val << 3) | u16::from(raw[i] - b'0');
                    i += 1;
                    digits += 1;
                }
                let byte = (val & 0xff) as u8;
                if byte == 0 {
                    return Err(CopyError::new(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\": 0x00",
                        None,
                    ));
                }
                out.push(byte);
            }
            b'x' => {
                if i + 1 < raw.len() && raw[i + 1].is_ascii_hexdigit() {
                    i += 1;
                    let mut val = 0u8;
                    let mut digits = 0usize;
                    while i < raw.len() && digits < 2 && raw[i].is_ascii_hexdigit() {
                        val = (val << 4) | hex_digit(raw[i]);
                        i += 1;
                        digits += 1;
                    }
                    if val == 0 {
                        return Err(CopyError::new(
                            "22021",
                            "invalid byte sequence for encoding \"UTF8\": 0x00",
                            None,
                        ));
                    }
                    out.push(val);
                } else {
                    out.push(b'x');
                    i += 1;
                }
            }
            other => {
                if other == 0 {
                    return Err(CopyError::new(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\": 0x00",
                        None,
                    ));
                }
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| {
        CopyError::new(
            "22021",
            "invalid byte sequence for encoding \"UTF8\"",
            None,
        )
    })
}

/// Incremental PostgreSQL 18 CSV-format COPY IN stream decoder.
/// Preserves bounded record, quote, escape, CR/LF, and multi-byte UTF-8 state
/// across arbitrary `CopyData` (`d`) packet boundaries.
///
/// Unlike `CopyTextDecoder`, PostgreSQL 18 CSV mode treats `\.` as ordinary
/// literal data rather than an end-of-data marker, and distinguishes quoted
/// empty strings (`""`) from unquoted NULL fields.
pub(crate) struct CopyCsvDecoder {
    delimiter: u8,
    null_bytes: Vec<u8>,
    quote: u8,
    escape: u8,
    columns: Vec<String>,
    encoding: CopyEncoding,
    header: CopyHeader,
    header_consumed: bool,
    record_buf: Vec<u8>,
    max_field_bytes: usize,
    current_field_bytes: usize,
    max_line_bytes: usize,
    max_fields: usize,
    in_quote: bool,
    in_escape: bool,
    pending_cr: bool,
}

impl CopyCsvDecoder {
    pub(crate) fn new(
        delimiter: u8,
        null_bytes: Vec<u8>,
        quote: u8,
        escape: u8,
        columns: Vec<String>,
    ) -> Self {
        Self::with_max_line_bytes(
            delimiter,
            null_bytes,
            quote,
            escape,
            columns,
            DEFAULT_MAX_COPY_LINE_BYTES,
        )
    }

    pub(crate) fn with_max_line_bytes(
        delimiter: u8,
        null_bytes: Vec<u8>,
        quote: u8,
        escape: u8,
        columns: Vec<String>,
        max_line_bytes: usize,
    ) -> Self {
        Self {
            delimiter,
            null_bytes,
            quote,
            escape,
            columns,
            encoding: CopyEncoding::Utf8,
            header: CopyHeader::Off,
            header_consumed: false,
            record_buf: Vec::new(),
            max_field_bytes: DEFAULT_MAX_COPY_FIELD_BYTES,
            current_field_bytes: 0,
            max_line_bytes,
            max_fields: DEFAULT_MAX_COPY_FIELDS,
            in_quote: false,
            in_escape: false,
            pending_cr: false,
        }
    }

    pub(crate) fn with_max_field_bytes(mut self, max_field_bytes: usize) -> Self {
        self.max_field_bytes = max_field_bytes;
        self
    }

    pub(crate) fn with_max_fields(mut self, max_fields: usize) -> Self {
        self.max_fields = max_fields;
        self
    }

    pub(crate) fn with_encoding(mut self, encoding: CopyEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    pub(crate) fn with_header(mut self, header: CopyHeader) -> Self {
        self.header = header;
        self
    }

    #[cfg(test)]
    pub(crate) fn encoding(&self) -> CopyEncoding {
        self.encoding
    }

    #[cfg(test)]
    pub(crate) fn header(&self) -> CopyHeader {
        self.header
    }

    #[cfg(test)]
    pub(crate) fn header_consumed(&self) -> bool {
        self.header_consumed
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.record_buf.len()
    }

    #[cfg(test)]
    pub(crate) fn in_quote(&self) -> bool {
        self.in_quote
    }

    fn push_record_byte(&mut self, byte: u8) -> Result<(), CopyError> {
        if self.record_buf.len() >= self.max_line_bytes {
            return Err(CopyError::new(
                "54000",
                "COPY input line exceeds maximum allowed length",
                None,
            ));
        }
        self.record_buf.push(byte);
        Ok(())
    }

    fn push_field_byte(&mut self, byte: u8) -> Result<(), CopyError> {
        if self.current_field_bytes >= self.max_field_bytes {
            return Err(CopyError::new(
                "54000",
                "COPY input field exceeds maximum allowed length",
                None,
            ));
        }
        self.push_record_byte(byte)?;
        self.current_field_bytes += 1;
        Ok(())
    }

    /// Feed a `CopyData` payload chunk and return all complete decoded rows.
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Vec<Option<String>>>, CopyError> {
        let mut rows = Vec::new();
        for &byte in chunk {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == 0 {
                return Err(CopyError::new(
                    "22021",
                    "invalid byte sequence for encoding \"UTF8\": 0x00",
                    None,
                ));
            }
            if self.in_quote {
                if self.in_escape {
                    self.in_escape = false;
                    self.push_field_byte(byte)?;
                    continue;
                }
                if self.escape != self.quote && byte == self.escape {
                    self.in_escape = true;
                    self.push_field_byte(byte)?;
                    continue;
                }
                if byte == self.quote {
                    self.in_quote = false;
                }
                self.push_field_byte(byte)?;
            } else {
                match byte {
                    b'\n' => {
                        if let Some(row) = self.complete_record()? {
                            rows.push(row);
                        }
                    }
                    b'\r' => {
                        self.pending_cr = true;
                        if let Some(row) = self.complete_record()? {
                            rows.push(row);
                        }
                    }
                    other if other == self.delimiter => {
                        self.current_field_bytes = 0;
                        self.push_record_byte(other)?;
                    }
                    other => {
                        if other == self.quote {
                            self.in_quote = true;
                        }
                        self.push_field_byte(other)?;
                    }
                }
            }
        }
        Ok(rows)
    }

    /// Flush any final non-newline-terminated record when `CopyDone` arrives.
    pub(crate) fn finish(&mut self) -> Result<Option<Vec<Option<String>>>, CopyError> {
        self.pending_cr = false;
        if self.in_quote {
            self.validate_record_encoding()?;
            self.record_buf.clear();
            self.current_field_bytes = 0;
            self.in_quote = false;
            self.in_escape = false;
            return Err(CopyError::new(
                "22P04",
                "unterminated CSV quoted field",
                None,
            ));
        }
        if self.record_buf.is_empty() {
            return Ok(None);
        }
        self.complete_record()
    }

    fn validate_record_encoding(&self) -> Result<(), CopyError> {
        match self.encoding {
            CopyEncoding::Utf8 => {
                if std::str::from_utf8(self.record_buf.as_slice()).is_err() {
                    return Err(CopyError::new(
                        "22021",
                        format!(
                            "invalid byte sequence for encoding \"{}\"",
                            self.encoding.name()
                        ),
                        None,
                    ));
                }
            }
        }
        Ok(())
    }

    fn complete_record(&mut self) -> Result<Option<Vec<Option<String>>>, CopyError> {
        let result = self.complete_record_inner();
        self.record_buf.clear();
        self.current_field_bytes = 0;
        self.in_quote = false;
        self.in_escape = false;
        if self.record_buf.capacity() > RETAINED_COPY_LINE_BUF_CAPACITY {
            self.record_buf.shrink_to(RETAINED_COPY_LINE_BUF_CAPACITY);
        }
        result
    }

    fn complete_record_inner(&mut self) -> Result<Option<Vec<Option<String>>>, CopyError> {
        self.validate_record_encoding()?;
        if !self.header_consumed && self.header != CopyHeader::Off {
            self.header_consumed = true;
            match self.header {
                CopyHeader::Off => unreachable!(),
                CopyHeader::On => return Ok(None),
                CopyHeader::Match => {
                    let fields = self.decode_record_bytes()?;
                    for (idx, (field, expected_col)) in
                        fields.iter().zip(self.columns.iter()).enumerate()
                    {
                        match field {
                            Some(actual) if actual == expected_col => {}
                            Some(actual) => {
                                return Err(CopyError::new(
                                    "22P04",
                                    format!(
                                        "HEADER match failed for column {}: expected \"{expected_col}\", got \"{actual}\"",
                                        idx + 1
                                    ),
                                    None,
                                ));
                            }
                            None => {
                                return Err(CopyError::new(
                                    "22P04",
                                    format!(
                                        "HEADER match failed for column {}: expected \"{expected_col}\", got NULL",
                                        idx + 1
                                    ),
                                    None,
                                ));
                            }
                        }
                    }
                    return Ok(None);
                }
            }
        }
        self.decode_record_bytes().map(Some)
    }

    fn decode_record_bytes(&self) -> Result<Vec<Option<String>>, CopyError> {
        self.validate_record_encoding()?;
        let raw = self.record_buf.as_slice();
        let expected = self.columns.len();
        if expected == 0 {
            if raw.is_empty() {
                return Ok(Vec::new());
            }
            return Err(CopyError::new(
                "22P04",
                "extra data after last expected column",
                None,
            ));
        }

        let mut fields = Vec::with_capacity(expected);
        let mut i = 0usize;

        loop {
            if fields.len() >= self.max_fields {
                return Err(CopyError::new(
                    "54000",
                    "COPY input row field count exceeds maximum allowed field count",
                    None,
                ));
            }
            if fields.len() >= expected {
                return Err(CopyError::new(
                    "22P04",
                    "extra data after last expected column",
                    None,
                ));
            }

            let (field_bytes, was_quoted, has_more) = if i < raw.len() && raw[i] == self.quote {
                // Quoted CSV field: preserve embedded delimiters/newlines,
                // unescape doubled quote or custom escape sequences.
                i += 1;
                let mut out = Vec::new();
                let mut closed = false;
                while i < raw.len() {
                    let b = raw[i];
                    if self.escape == self.quote {
                        if b == self.quote {
                            if raw.get(i + 1) == Some(&self.quote) {
                                out.push(self.quote);
                                i += 2;
                                continue;
                            }
                            i += 1;
                            closed = true;
                            break;
                        }
                        out.push(b);
                        i += 1;
                    } else if b == self.escape {
                        if let Some(&next) = raw.get(i + 1)
                            && (next == self.quote || next == self.escape)
                        {
                            out.push(next);
                            i += 2;
                            continue;
                        }
                        out.push(b);
                        i += 1;
                    } else if b == self.quote {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        out.push(b);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(CopyError::new(
                        "22P04",
                        "unterminated CSV quoted field",
                        None,
                    ));
                }
                let has_more = if i == raw.len() {
                    false
                } else if raw[i] == self.delimiter {
                    i += 1;
                    true
                } else {
                    return Err(CopyError::new(
                        "22P04",
                        "unterminated CSV quoted field",
                        None,
                    ));
                };
                (out, true, has_more)
            } else {
                // Unquoted CSV field: quote character must not appear unquoted.
                let start = i;
                let mut has_more = false;
                while i < raw.len() {
                    let b = raw[i];
                    if b == self.delimiter {
                        has_more = true;
                        break;
                    }
                    if b == self.quote {
                        return Err(CopyError::new(
                            "22P04",
                            "unterminated CSV quoted field",
                            None,
                        ));
                    }
                    i += 1;
                }
                let slice = &raw[start..i];
                if has_more {
                    i += 1;
                }
                (slice.to_vec(), false, has_more)
            };

            let decoded = if !was_quoted && field_bytes.as_slice() == self.null_bytes.as_slice() {
                None
            } else {
                let text = String::from_utf8(field_bytes).map_err(|_| {
                    CopyError::new(
                        "22021",
                        format!(
                            "invalid byte sequence for encoding \"{}\"",
                            self.encoding.name()
                        ),
                        None,
                    )
                })?;
                Some(text)
            };
            fields.push(decoded);

            if !has_more {
                break;
            }
        }

        if fields.len() < expected {
            let missing_col = &self.columns[fields.len()];
            return Err(CopyError::new(
                "22P04",
                format!("missing data for column \"{missing_col}\""),
                None,
            ));
        }

        Ok(fields)
    }
}

/// PostgreSQL 18 binary COPY file signature (11 bytes): `PGCOPY\n\377\r\n\0`.
pub(crate) const COPY_BINARY_SIGNATURE: [u8; 11] = [
    b'P', b'G', b'C', b'O', b'P', b'Y', b'\n', 0xff, b'\r', b'\n', 0x00,
];

/// Fixed PostgreSQL 18 binary COPY header size: 11-byte signature + 4-byte flags
/// + 4-byte header extension length.
pub(crate) const COPY_BINARY_FIXED_HEADER_LEN: usize = 19;

const DEFAULT_MAX_COPY_BINARY_ROW_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
enum BinaryDecodeState {
    Header {
        buf: [u8; COPY_BINARY_FIXED_HEADER_LEN],
        filled: usize,
    },
    HeaderExtension {
        remaining: usize,
    },
    TupleFieldCount {
        buf: [u8; 2],
        filled: usize,
    },
    FieldLength {
        col_idx: usize,
        buf: [u8; 4],
        filled: usize,
    },
    FieldData {
        col_idx: usize,
        buf: Vec<u8>,
        remaining: usize,
    },
    TrailerSeen,
}

/// Incremental PostgreSQL 18 binary-format COPY IN stream decoder.
/// Parses the 19-byte fixed header (`PGCOPY\n\377\r\n\0` + flags + extension
/// length), skips any header extension area in O(1) memory, and decodes
/// big-endian tuple field counts, `-1` NULL lengths, raw byte payloads, and
/// `-1` file trailers across arbitrary `CopyData` (`d`) packet boundaries.
pub(crate) struct CopyBinaryDecoder {
    expected_columns: usize,
    max_field_bytes: usize,
    max_row_bytes: usize,
    max_fields: usize,
    state: BinaryDecodeState,
    header_flags: u32,
    header_ext_len: usize,
    current_row: Vec<Option<Vec<u8>>>,
    current_row_bytes: usize,
    trailer_seen: bool,
}

impl CopyBinaryDecoder {
    pub(crate) fn new(expected_columns: usize) -> Self {
        Self::with_max_row_bytes(expected_columns, DEFAULT_MAX_COPY_BINARY_ROW_BYTES)
    }

    pub(crate) fn with_max_row_bytes(expected_columns: usize, max_row_bytes: usize) -> Self {
        Self {
            expected_columns,
            max_field_bytes: DEFAULT_MAX_COPY_FIELD_BYTES,
            max_row_bytes,
            max_fields: DEFAULT_MAX_COPY_FIELDS,
            state: BinaryDecodeState::Header {
                buf: [0u8; COPY_BINARY_FIXED_HEADER_LEN],
                filled: 0,
            },
            header_flags: 0,
            header_ext_len: 0,
            current_row: Vec::with_capacity(expected_columns),
            current_row_bytes: 0,
            trailer_seen: false,
        }
    }

    pub(crate) fn with_max_field_bytes(mut self, max_field_bytes: usize) -> Self {
        self.max_field_bytes = max_field_bytes;
        self
    }

    pub(crate) fn with_max_fields(mut self, max_fields: usize) -> Self {
        self.max_fields = max_fields;
        self
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.current_row_bytes
    }

    #[cfg(test)]
    pub(crate) fn header_flags(&self) -> u32 {
        self.header_flags
    }

    #[cfg(test)]
    pub(crate) fn header_ext_len(&self) -> usize {
        self.header_ext_len
    }

    pub(crate) fn trailer_seen(&self) -> bool {
        self.trailer_seen
    }

    /// Feed a `CopyData` payload chunk and return all complete decoded binary rows.
    pub(crate) fn feed(
        &mut self,
        chunk: &[u8],
    ) -> Result<Vec<Vec<Option<Vec<u8>>>>, CopyError> {
        let mut rows = Vec::new();
        let mut offset = 0usize;

        while offset < chunk.len() {
            let mut next_state: Option<BinaryDecodeState> = None;
            let mut completed_field: Option<(usize, Option<Vec<u8>>)> = None;

            match &mut self.state {
                BinaryDecodeState::Header { buf, filled } => {
                    let prev_filled = *filled;
                    let need = COPY_BINARY_FIXED_HEADER_LEN - *filled;
                    let take = need.min(chunk.len() - offset);
                    buf[*filled..*filled + take].copy_from_slice(&chunk[offset..offset + take]);
                    *filled += take;
                    offset += take;
                    if prev_filled < 11 && *filled >= 11 && buf[..11] != COPY_BINARY_SIGNATURE {
                        return Err(CopyError::new(
                            "22P04",
                            "COPY file signature not recognized",
                            None,
                        ));
                    }
                    if prev_filled < 15 && *filled >= 15 {
                        let flags = u32::from_be_bytes([buf[11], buf[12], buf[13], buf[14]]);
                        if flags & 0xFFFF_0000 != 0 {
                            return Err(CopyError::new(
                                "22P04",
                                "unrecognized critical flags in COPY file header",
                                None,
                            ));
                        }
                        self.header_flags = flags;
                    }
                    if *filled == COPY_BINARY_FIXED_HEADER_LEN {
                        let ext_len = i32::from_be_bytes([buf[15], buf[16], buf[17], buf[18]]);
                        if ext_len < 0 {
                            return Err(CopyError::new(
                                "22P04",
                                "invalid COPY file header extension length",
                                None,
                            ));
                        }
                        self.header_ext_len = ext_len as usize;
                        next_state = Some(if ext_len == 0 {
                            BinaryDecodeState::TupleFieldCount {
                                buf: [0u8; 2],
                                filled: 0,
                            }
                        } else {
                            BinaryDecodeState::HeaderExtension {
                                remaining: ext_len as usize,
                            }
                        });
                    }
                }
                BinaryDecodeState::HeaderExtension { remaining } => {
                    let take = (*remaining).min(chunk.len() - offset);
                    *remaining -= take;
                    offset += take;
                    if *remaining == 0 {
                        next_state = Some(BinaryDecodeState::TupleFieldCount {
                            buf: [0u8; 2],
                            filled: 0,
                        });
                    }
                }
                BinaryDecodeState::TupleFieldCount { buf, filled } => {
                    let need = 2 - *filled;
                    let take = need.min(chunk.len() - offset);
                    buf[*filled..*filled + take].copy_from_slice(&chunk[offset..offset + take]);
                    *filled += take;
                    offset += take;
                    if *filled == 2 {
                        let count = i16::from_be_bytes(*buf);
                        if count == -1 {
                            self.trailer_seen = true;
                            next_state = Some(BinaryDecodeState::TrailerSeen);
                        } else if count < 0 {
                            return Err(CopyError::new(
                                "22P04",
                                format!(
                                    "row field count is {count}, expected {}",
                                    self.expected_columns
                                ),
                                None,
                            ));
                        } else if count as usize > self.max_fields {
                            return Err(CopyError::new(
                                "54000",
                                "COPY input row field count exceeds maximum allowed field count",
                                None,
                            ));
                        } else if count as usize != self.expected_columns {
                            return Err(CopyError::new(
                                "22P04",
                                format!(
                                    "row field count is {count}, expected {}",
                                    self.expected_columns
                                ),
                                None,
                            ));
                        } else if self.expected_columns == 0 {
                            rows.push(Vec::new());
                            next_state = Some(BinaryDecodeState::TupleFieldCount {
                                buf: [0u8; 2],
                                filled: 0,
                            });
                        } else {
                            self.current_row.clear();
                            self.current_row_bytes = 0;
                            next_state = Some(BinaryDecodeState::FieldLength {
                                col_idx: 0,
                                buf: [0u8; 4],
                                filled: 0,
                            });
                        }
                    }
                }
                BinaryDecodeState::FieldLength {
                    col_idx,
                    buf,
                    filled,
                } => {
                    let need = 4 - *filled;
                    let take = need.min(chunk.len() - offset);
                    buf[*filled..*filled + take].copy_from_slice(&chunk[offset..offset + take]);
                    *filled += take;
                    offset += take;
                    if *filled == 4 {
                        let col = *col_idx;
                        let len = i32::from_be_bytes(*buf);
                        if len == -1 {
                            completed_field = Some((col, None));
                        } else if len < -1 {
                            return Err(CopyError::new(
                                "22P04",
                                format!("invalid binary field length {len}"),
                                None,
                            ));
                        } else {
                            let field_len = len as usize;
                            if field_len > self.max_field_bytes {
                                return Err(CopyError::new(
                                    "54000",
                                    "COPY binary field exceeds maximum allowed length",
                                    None,
                                ));
                            }
                            let next_row_bytes = self
                                .current_row_bytes
                                .checked_add(field_len)
                                .ok_or_else(|| {
                                    CopyError::new(
                                        "54000",
                                        "COPY binary row exceeds maximum allowed length",
                                        None,
                                    )
                                })?;
                            if next_row_bytes > self.max_row_bytes {
                                return Err(CopyError::new(
                                    "54000",
                                    "COPY binary row exceeds maximum allowed length",
                                    None,
                                ));
                            }
                            self.current_row_bytes = next_row_bytes;
                            if field_len == 0 {
                                completed_field = Some((col, Some(Vec::new())));
                            } else {
                                let reserve = field_len.min(64 * 1024);
                                next_state = Some(BinaryDecodeState::FieldData {
                                    col_idx: col,
                                    buf: Vec::with_capacity(reserve),
                                    remaining: field_len,
                                });
                            }
                        }
                    }
                }
                BinaryDecodeState::FieldData {
                    col_idx,
                    buf,
                    remaining,
                } => {
                    let take = (*remaining).min(chunk.len() - offset);
                    buf.extend_from_slice(&chunk[offset..offset + take]);
                    *remaining -= take;
                    offset += take;
                    if *remaining == 0 {
                        let col = *col_idx;
                        let field_bytes = std::mem::take(buf);
                        completed_field = Some((col, Some(field_bytes)));
                    }
                }
                BinaryDecodeState::TrailerSeen => {
                    return Err(CopyError::new(
                        "22P04",
                        "unexpected data after binary COPY file trailer",
                        None,
                    ));
                }
            }

            if let Some(state) = next_state {
                self.state = state;
            }
            if let Some((completed_col, field_value)) = completed_field {
                self.current_row.push(field_value);
                self.advance_after_field(completed_col, &mut rows);
            }
        }

        Ok(rows)
    }

    fn advance_after_field(
        &mut self,
        completed_col: usize,
        rows: &mut Vec<Vec<Option<Vec<u8>>>>,
    ) {
        let next_col = completed_col + 1;
        if next_col == self.expected_columns {
            let row = std::mem::replace(
                &mut self.current_row,
                Vec::with_capacity(self.expected_columns),
            );
            self.current_row_bytes = 0;
            rows.push(row);
            self.state = BinaryDecodeState::TupleFieldCount {
                buf: [0u8; 2],
                filled: 0,
            };
        } else {
            self.state = BinaryDecodeState::FieldLength {
                col_idx: next_col,
                buf: [0u8; 4],
                filled: 0,
            };
        }
    }

    /// Validate binary stream termination when protocol `CopyDone` (`c`) arrives.
    /// Per PG 18 `REL_18_0` `copyfromparse.c::ReceiveCopyBegin` & `CopyFromBinaryOneRow`:
    /// - Explicit `-1` trailer (`TrailerSeen`) is valid.
    /// - Clean EOF at tuple boundary (`TupleFieldCount { filled: 0, .. }`) is
    ///   accepted at protocol EOF.
    /// - Truncated 19-byte fixed header rejects with `22P04` ("COPY file signature not recognized").
    /// - Truncated extension, partial field count, field length, or field
    ///   payload rejects with `22P04` ("unexpected EOF in COPY data").
    pub(crate) fn finish(&mut self) -> Result<(), CopyError> {
        match &self.state {
            BinaryDecodeState::TrailerSeen => Ok(()),
            BinaryDecodeState::TupleFieldCount { filled: 0, .. } => Ok(()),
            BinaryDecodeState::Header { .. } => Err(CopyError::new(
                "22P04",
                "COPY file signature not recognized",
                None,
            )),
            BinaryDecodeState::HeaderExtension { .. }
            | BinaryDecodeState::TupleFieldCount { .. }
            | BinaryDecodeState::FieldLength { .. }
            | BinaryDecodeState::FieldData { .. } => Err(CopyError::new(
                "22P04",
                "unexpected EOF in COPY data",
                None,
            )),
        }
    }
}

enum CopyInDecodedBatch {
    Text(Vec<Vec<Option<String>>>),
    Binary(Vec<Vec<Option<Vec<u8>>>>),
}

impl CopyInDecodedBatch {
    fn is_empty(&self) -> bool {
        match self {
            Self::Text(rows) => rows.is_empty(),
            Self::Binary(rows) => rows.is_empty(),
        }
    }

    fn row_count(&self) -> u64 {
        match self {
            Self::Text(rows) => rows.len() as u64,
            Self::Binary(rows) => rows.len() as u64,
        }
    }

    fn staged_bytes(&self) -> usize {
        match self {
            Self::Text(rows) => rows
                .iter()
                .flat_map(|row| row.iter())
                .map(|cell| cell.as_ref().map_or(0, String::len))
                .sum(),
            Self::Binary(rows) => rows
                .iter()
                .flat_map(|row| row.iter())
                .map(|cell| cell.as_ref().map_or(0, Vec::len))
                .sum(),
        }
    }
}

enum CopyInDecoder {
    Text(CopyTextDecoder),
    Csv(CopyCsvDecoder),
    Binary(CopyBinaryDecoder),
}

impl CopyInDecoder {
    fn is_binary(&self) -> bool {
        matches!(self, Self::Binary(_))
    }

    fn buffered_bytes(&self) -> usize {
        match self {
            Self::Text(decoder) => decoder.buffered_bytes(),
            Self::Csv(decoder) => decoder.buffered_bytes(),
            Self::Binary(decoder) => decoder.buffered_bytes(),
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<CopyInDecodedBatch, CopyError> {
        match self {
            Self::Text(decoder) => decoder.feed(chunk).map(CopyInDecodedBatch::Text),
            Self::Csv(decoder) => decoder.feed(chunk).map(CopyInDecodedBatch::Text),
            Self::Binary(decoder) => decoder.feed(chunk).map(CopyInDecodedBatch::Binary),
        }
    }

    fn finish(&mut self) -> Result<Option<CopyInDecodedBatch>, CopyError> {
        match self {
            Self::Text(decoder) => decoder
                .finish()
                .map(|row| row.map(|r| CopyInDecodedBatch::Text(vec![r]))),
            Self::Csv(decoder) => decoder
                .finish()
                .map(|row| row.map(|r| CopyInDecodedBatch::Text(vec![r]))),
            Self::Binary(decoder) => decoder.finish().map(|()| None),
        }
    }
}

/// Outcome of executing a COPY statement over a live PostgreSQL wire connection.
pub(crate) enum CopyExecutionOutcome {
    /// COPY succeeded and `CommandComplete` has been written.
    Completed { copied_rows: u64 },
    /// COPY failed and `ErrorResponse` has been written. When `discard_tail`
    /// is true, subsequent in-flight `d`/`c`/`f` messages from the client must
    /// be dropped cleanly without being misinterpreted as new commands.
    Failed { discard_tail: bool },
    /// Client sent Terminate (`X`) or disconnected (EOF) during COPY transfer.
    Terminate,
}

const COPY_IN_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[cfg(test)]
static COPY_IN_OPEN_GUARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn copy_in_open_guards_for_test() -> usize {
    COPY_IN_OPEN_GUARDS.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyInBarrierPoint {
    /// Fires when COPY IN has staged at least `after_rows` valid rows and is
    /// actively waiting in the cancellable socket read loop (after a read poll
    /// slice sees no further client bytes yet). Does not block the worker thread.
    WaitingForNextInput { after_rows: u64 },
    /// Pauses after `CopyDone` (`c`) and `decoder.finish()` have completed,
    /// right before the pre-finish cancellation check and `pg_copy_in_finish()`.
    BeforeFinish,
    /// Pauses right after `pg_copy_in_finish()` returned `Ok(count)`, before
    /// writing `CommandComplete` (`COPY n`).
    AfterFinishBeforeComplete,
}

#[cfg(test)]
struct CopyInBarrierState {
    target_table: String,
    point: CopyInBarrierPoint,
    entered: std::sync::mpsc::SyncSender<u64>,
    release: Option<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
static COPY_IN_BARRIER: std::sync::Mutex<Option<CopyInBarrierState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyInBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyInBarrierGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_IN_BARRIER.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot observer that notifies once COPY IN has
/// staged at least `after_rows` valid rows and entered its active socket wait
/// loop for the next frontend message.
#[cfg(test)]
pub(crate) fn install_copy_in_wait_observer(
    target_table: &str,
    after_rows: u64,
) -> (CopyInBarrierGuard, std::sync::mpsc::Receiver<u64>) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = COPY_IN_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyInBarrierState {
        target_table: target_table.to_ascii_lowercase(),
        point: CopyInBarrierPoint::WaitingForNextInput { after_rows },
        entered: entered_tx,
        release: None,
    });
    (CopyInBarrierGuard { _private: () }, entered_rx)
}

/// Install a deterministic one-shot COPY IN race barrier at `BeforeFinish` or
/// `AfterFinishBeforeComplete`.
#[cfg(test)]
pub(crate) fn install_copy_in_barrier(
    target_table: &str,
    point: CopyInBarrierPoint,
) -> (
    CopyInBarrierGuard,
    std::sync::mpsc::Receiver<u64>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = COPY_IN_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyInBarrierState {
        target_table: target_table.to_ascii_lowercase(),
        point,
        entered: entered_tx,
        release: Some(release_rx),
    });
    (CopyInBarrierGuard { _private: () }, entered_rx, release_tx)
}

#[cfg(test)]
fn maybe_notify_copy_in_waiting(table_name: &str, staged_rows: u64) {
    let pending = {
        let mut slot = COPY_IN_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.target_table.eq_ignore_ascii_case(table_name)
                && matches!(
                    state.point,
                    CopyInBarrierPoint::WaitingForNextInput { after_rows }
                        if staged_rows >= after_rows
                )
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let _ = state.entered.send(staged_rows);
    }
}

#[cfg(test)]
fn maybe_pause_copy_in(point: CopyInBarrierPoint, table_name: &str, rows: u64) {
    let pending = {
        let mut slot = COPY_IN_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.point == point && state.target_table.eq_ignore_ascii_case(table_name)
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let _ = state.entered.send(rows);
        if let Some(release) = state.release {
            let _ = release.recv();
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyInErrorWriteFaultMode {
    /// Fail before writing any bytes of the ErrorResponse frame.
    FailBeforeFirstByte,
    /// Write `prefix_bytes` of the encoded ErrorResponse frame to the TCP
    /// socket, mark framing broken, and fail with BrokenPipe so the worker
    /// closes immediately without splicing FATAL/C/Z onto the partial frame.
    FailAfterPartialPrefix { prefix_bytes: usize },
}

#[cfg(test)]
struct CopyInErrorWriteFaultState {
    target_table: Option<String>,
    mode: CopyInErrorWriteFaultMode,
}

#[cfg(test)]
static COPY_IN_ERROR_WRITE_FAULT: std::sync::Mutex<Option<CopyInErrorWriteFaultState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyInErrorWriteFaultGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyInErrorWriteFaultGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_IN_ERROR_WRITE_FAULT.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot transport failure at the COPY IN
/// `ErrorResponse` write boundary without mocking storage or transactions.
#[cfg(test)]
pub(crate) fn install_copy_in_error_write_fault(
    target_table: Option<&str>,
    mode: CopyInErrorWriteFaultMode,
) -> CopyInErrorWriteFaultGuard {
    let mut slot = COPY_IN_ERROR_WRITE_FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyInErrorWriteFaultState {
        target_table: target_table.map(str::to_ascii_lowercase),
        mode,
    });
    CopyInErrorWriteFaultGuard { _private: () }
}

#[cfg(test)]
fn maybe_fail_copy_in_error_write(
    socket: &mut PgTransport,
    table_name: Option<&str>,
    state: &str,
    message: &str,
    position: Option<usize>,
) -> Option<io::Result<()>> {
    let mode = {
        let mut slot = COPY_IN_ERROR_WRITE_FAULT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|fault| {
            match (&fault.target_table, table_name) {
                (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
                (None, _) => true,
                (Some(_), None) => false,
            }
        });
        if matches {
            slot.take().map(|fault| fault.mode)
        } else {
            None
        }
    }?;
    if let CopyInErrorWriteFaultMode::FailAfterPartialPrefix { prefix_bytes } = mode {
        let mut encoded = Vec::new();
        if write_error_position(&mut encoded, "ERROR", state, message, position).is_ok() {
            let n = prefix_bytes.min(encoded.len());
            if n > 0 {
                let _ = socket.write_all(&encoded[..n]);
                let _ = socket.flush();
            }
        }
    }
    socket.mark_framing_broken();
    Some(Err(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "injected COPY IN error reply write failure",
    )))
}

fn write_copy_in_error(
    socket: &mut PgTransport,
    table_name: Option<&str>,
    state: &str,
    message: &str,
    position: Option<usize>,
) -> io::Result<()> {
    let _ = table_name;
    let safe = sanitize_copy_out_error_message(message);
    #[cfg(test)]
    if let Some(result) =
        maybe_fail_copy_in_error_write(socket, table_name, state, safe.as_ref(), position)
    {
        return result;
    }
    let result = write_error_position(socket, "ERROR", state, safe.as_ref(), position);
    if result.is_err() {
        socket.mark_framing_broken();
    }
    result
}

fn write_copy_in_frame(socket: &mut PgTransport, tag: u8, body: &[u8]) -> io::Result<()> {
    let result = write_message(socket, tag, body);
    if result.is_err() {
        socket.mark_framing_broken();
    }
    result
}

struct CopyInAbortGuard<'a> {
    context: &'a dyn TiDBContext,
    active: bool,
}

impl<'a> CopyInAbortGuard<'a> {
    fn new(context: &'a dyn TiDBContext) -> Self {
        #[cfg(test)]
        COPY_IN_OPEN_GUARDS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self {
            context,
            active: true,
        }
    }

    fn abort(&mut self) {
        if self.active {
            self.active = false;
            let _ = self.context.pg_copy_in_abort();
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for CopyInAbortGuard<'_> {
    fn drop(&mut self) {
        self.abort();
        #[cfg(test)]
        COPY_IN_OPEN_GUARDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Execute an opened `COPY ... FROM STDIN` (text, CSV, or binary format) over
/// the shared session write handle for either Simple Query (`Q`) or Extended
/// Query (`E`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_copy_in(
    socket: &mut PgTransport,
    sql: &str,
    stmt: &CopyStatement,
    context: &dyn TiDBContext,
    session: &mut PgSession,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    tracker: &Arc<CopyInResourceTracker>,
) -> io::Result<CopyExecutionOutcome> {
    if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Ok(CopyExecutionOutcome::Terminate);
    }

    let CopySource::Table { relation, columns } = &stmt.source else {
        write_copy_in_error(
            socket,
            None,
            "42601",
            "COPY FROM requires a table target",
            stmt.span.pg_position(sql),
        )?;
        return Ok(CopyExecutionOutcome::Failed {
            discard_tail: false,
        });
    };
    let table_name = relation.table.value.as_str();

    if session.is_transaction_read_only(context) {
        write_copy_in_error(
            socket,
            Some(table_name),
            "25006",
            "cannot execute COPY FROM in a read-only transaction",
            None,
        )?;
        return Ok(CopyExecutionOutcome::Failed {
            discard_tail: false,
        });
    }

    if let Err(error) = session.effective_explicit_path(context) {
        write_copy_in_error(
            socket,
            Some(table_name),
            sqlstate(&error),
            &error.to_string(),
            None,
        )?;
        return Ok(CopyExecutionOutcome::Failed {
            discard_tail: false,
        });
    }

    let encoding = match stmt.options.effective_encoding(session.client_encoding()) {
        Ok(encoding) => encoding,
        Err(error) => {
            write_copy_in_error(
                socket,
                Some(table_name),
                error.state,
                &error.message,
                error.pg_position(sql),
            )?;
            return Ok(CopyExecutionOutcome::Failed {
                discard_tail: false,
            });
        }
    };

    let database = relation.database.as_ref().map(|ident| ident.value.clone());
    let schema = relation.schema.as_ref().map(|ident| ident.value.clone());
    let table = relation.table.value.clone();
    let col_list = columns.as_ref().map(|list| {
        list.columns
            .iter()
            .map(|ident| (ident.value.clone(), ident.quoted))
            .collect::<Vec<_>>()
    });

    let target = match context.pg_copy_in_begin(database, schema, table, col_list) {
        Ok(target) => target,
        Err(error) => {
            let state = sqlstate(&error);
            let pos = if matches!(state, "42P01" | "3F000" | "42809" | "0A000") {
                relation.span.pg_position(sql)
            } else {
                None
            };
            write_copy_in_error(socket, Some(table_name), state, &error.to_string(), pos)?;
            return Ok(CopyExecutionOutcome::Failed {
                discard_tail: false,
            });
        }
    };

    let mut guard = CopyInAbortGuard::new(context);
    let budget = tracker.budget();
    if target.columns.len() > budget.max_fields {
        tracker.record_rejection();
        guard.abort();
        write_copy_in_error(
            socket,
            Some(table_name),
            "54000",
            "COPY input column count exceeds maximum allowed field count",
            None,
        )?;
        return Ok(CopyExecutionOutcome::Failed {
            discard_tail: false,
        });
    }

    let mut admission = match tracker.try_admit(budget) {
        Ok(admission) => admission,
        Err(budget_err) => {
            guard.abort();
            write_copy_in_error(
                socket,
                Some(table_name),
                budget_err.sqlstate(),
                budget_err.message(),
                None,
            )?;
            return Ok(CopyExecutionOutcome::Failed {
                discard_tail: false,
            });
        }
    };

    let col_names: Vec<String> = target.columns.iter().map(|col| col.name.clone()).collect();
    let mut decoder = match stmt.options.effective_format() {
        CopyFormat::Text => CopyInDecoder::Text(
            CopyTextDecoder::with_max_line_bytes(
                stmt.options.effective_delimiter(),
                stmt.options.effective_null().as_bytes().to_vec(),
                col_names,
                budget.max_line_bytes,
            )
            .with_max_field_bytes(budget.max_field_bytes)
            .with_max_fields(budget.max_fields)
            .with_encoding(encoding),
        ),
        CopyFormat::Csv => CopyInDecoder::Csv(
            CopyCsvDecoder::with_max_line_bytes(
                stmt.options.effective_delimiter(),
                stmt.options.effective_null().as_bytes().to_vec(),
                stmt.options.effective_quote(),
                stmt.options.effective_escape(),
                col_names,
                budget.max_line_bytes,
            )
            .with_max_field_bytes(budget.max_field_bytes)
            .with_max_fields(budget.max_fields)
            .with_encoding(encoding)
            .with_header(stmt.options.effective_header()),
        ),
        CopyFormat::Binary => CopyInDecoder::Binary(
            CopyBinaryDecoder::with_max_row_bytes(target.columns.len(), budget.max_line_bytes)
                .with_max_field_bytes(budget.max_field_bytes)
                .with_max_fields(budget.max_fields),
        ),
    };

    let response_body = match encode_copy_in_response(target.columns.len(), decoder.is_binary()) {
        Ok(body) => body,
        Err(error) => {
            guard.abort();
            admission.release();
            write_copy_in_error(socket, Some(table_name), error.state, &error.message, None)?;
            return Ok(CopyExecutionOutcome::Failed {
                discard_tail: false,
            });
        }
    };
    if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        guard.abort();
        admission.release();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        guard.abort();
        admission.release();
        write_copy_in_error(
            socket,
            Some(table_name),
            "57014",
            "canceling statement due to user request",
            None,
        )?;
        return Ok(CopyExecutionOutcome::Failed {
            discard_tail: false,
        });
    }
    write_copy_in_frame(socket, b'G', &response_body)?;

    let previous_timeout = socket.read_timeout().ok().flatten();
    let effective_idle_budget = match previous_timeout.filter(|timeout| !timeout.is_zero()) {
        Some(prev) => Some(prev.min(budget.max_idle_duration)),
        None => Some(budget.max_idle_duration),
    };
    let total_deadline = Instant::now().checked_add(budget.max_total_duration);
    let poll_timeout = COPY_IN_CANCEL_POLL_INTERVAL
        .min(budget.max_idle_duration.max(Duration::from_millis(1)))
        .min(budget.max_total_duration.max(Duration::from_millis(1)));
    let poll_timeout = effective_idle_budget
        .map(|timeout| timeout.min(poll_timeout).max(Duration::from_millis(1)))
        .unwrap_or(poll_timeout);
    socket.set_read_timeout(Some(poll_timeout))?;

    let result = execute_copy_in_loop(
        socket,
        table_name,
        context,
        cancel,
        shutdown,
        &mut guard,
        &mut admission,
        &mut decoder,
        effective_idle_budget,
        total_deadline,
    );
    let _ = socket.set_read_timeout(previous_timeout);
    // Explicitly tear down the session handle and decoder buffers before
    // releasing the admission lease so accounting drops to zero only after
    // staged state is freed.
    drop(guard);
    drop(decoder);
    drop(admission);
    result
}

#[allow(clippy::too_many_arguments)]
fn execute_copy_in_loop(
    socket: &mut PgTransport,
    table_name: &str,
    context: &dyn TiDBContext,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    guard: &mut CopyInAbortGuard<'_>,
    admission: &mut CopyInAdmissionGuard,
    decoder: &mut CopyInDecoder,
    idle_budget: Option<Duration>,
    total_deadline: Option<Instant>,
) -> io::Result<CopyExecutionOutcome> {
    let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
    let budget = admission.budget();
    #[cfg(test)]
    let mut staged_rows: u64 = 0;

    loop {
        if is_shutdown() {
            guard.abort();
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        if cancel.is_cancelled() {
            guard.abort();
            admission.release();
            write_copy_in_error(
                socket,
                Some(table_name),
                "57014",
                "canceling statement due to user request",
                None,
            )?;
            return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
        }
        let (tag, body) = match read_message_cancellable(
            socket,
            FrontendPhase::Ready,
            cancel,
            shutdown,
            idle_budget,
            total_deadline,
            || {
                #[cfg(test)]
                maybe_notify_copy_in_waiting(table_name, staged_rows);
            },
            |tag, body_len| {
                if tag != b'd' {
                    return FrameAdmission::Accept;
                }
                let frame_len = body_len.saturating_add(4);
                if frame_len > budget.max_frame_bytes {
                    admission.record_rejection();
                    return FrameAdmission::RejectAndClose(
                        "COPY data frame exceeds maximum allowed length",
                    );
                }
                if admission.reserve_input_bytes(body_len).is_err() {
                    return FrameAdmission::RejectAndDrain;
                }
                FrameAdmission::Accept
            },
        ) {
            Ok(CancellableWireMessage::Message(tag, body)) => (tag, body),
            Ok(CancellableWireMessage::FrameRejected) => {
                guard.abort();
                admission.release();
                write_copy_in_error(
                    socket,
                    Some(table_name),
                    CopyInBudgetError::TotalInputBytesExceeded.sqlstate(),
                    CopyInBudgetError::TotalInputBytesExceeded.message(),
                    None,
                )?;
                return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
            }
            Ok(CancellableWireMessage::IdleTimeout) => {
                admission.record_rejection();
                guard.abort();
                admission.release();
                write_copy_in_error(
                    socket,
                    Some(table_name),
                    "57014",
                    "COPY IN input idle timeout exceeded",
                    None,
                )?;
                return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
            }
            Ok(CancellableWireMessage::TotalDeadlineExceeded) => {
                admission.record_rejection();
                guard.abort();
                admission.release();
                write_copy_in_error(
                    socket,
                    Some(table_name),
                    "57014",
                    "COPY IN total input deadline exceeded",
                    None,
                )?;
                return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
            }
            Ok(CancellableWireMessage::Cancelled) => {
                guard.abort();
                admission.release();
                if is_shutdown() {
                    return Ok(CopyExecutionOutcome::Terminate);
                }
                write_copy_in_error(
                    socket,
                    Some(table_name),
                    "57014",
                    "canceling statement due to user request",
                    None,
                )?;
                return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
            }
            Ok(CancellableWireMessage::Shutdown | CancellableWireMessage::Eof) => {
                guard.abort();
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::NotConnected
                ) =>
            {
                guard.abort();
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::TimedOut
                    || (error.kind() == io::ErrorKind::InvalidData
                        && error.to_string().contains("invalid message length"))
                {
                    admission.record_rejection();
                }
                guard.abort();
                admission.release();
                return Err(error);
            }
        };
        if is_shutdown() {
            guard.abort();
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        if tag == b'X' && body.is_empty() {
            guard.abort();
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        if cancel.is_cancelled() {
            guard.abort();
            admission.release();
            write_copy_in_error(
                socket,
                Some(table_name),
                "57014",
                "canceling statement due to user request",
                None,
            )?;
            return Ok(CopyExecutionOutcome::Failed {
                discard_tail: !matches!(tag, b'c' | b'f'),
            });
        }
        match tag {
            b'd' => {
                if body.is_empty() {
                    continue;
                }
                let batch = match decoder.feed(&body) {
                    Ok(batch) => batch,
                    Err(error) => {
                        if error.state == "54000" {
                            admission.record_rejection();
                        }
                        guard.abort();
                        admission.release();
                        write_copy_in_error(
                            socket,
                            Some(table_name),
                            error.state,
                            &error.message,
                            None,
                        )?;
                        return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
                    }
                };
                let batch_rows = batch.row_count();
                let batch_bytes = batch.staged_bytes();
                if let Err(budget_err) = admission.update_memory_and_rows(
                    decoder.buffered_bytes(),
                    batch_bytes,
                    batch_rows,
                ) {
                    guard.abort();
                    admission.release();
                    write_copy_in_error(
                        socket,
                        Some(table_name),
                        budget_err.sqlstate(),
                        budget_err.message(),
                        None,
                    )?;
                    return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
                }
                if !batch.is_empty() {
                    let push_result = match batch {
                        CopyInDecodedBatch::Text(rows) => context.pg_copy_in_push_rows(rows),
                        CopyInDecodedBatch::Binary(rows) => {
                            context.pg_copy_in_push_binary_rows(rows)
                        }
                    };
                    if let Err(error) = push_result {
                        guard.abort();
                        admission.release();
                        write_copy_in_error(
                            socket,
                            Some(table_name),
                            sqlstate(&error),
                            &error.to_string(),
                            None,
                        )?;
                        return Ok(CopyExecutionOutcome::Failed { discard_tail: true });
                    }
                    #[cfg(test)]
                    {
                        staged_rows += batch_rows;
                    }
                }
            }
            b'c' => {
                if !body.is_empty() {
                    guard.abort();
                    admission.release();
                    write_copy_in_error(
                        socket,
                        Some(table_name),
                        "08P01",
                        "CopyDone message must have empty body",
                        None,
                    )?;
                    return Ok(CopyExecutionOutcome::Failed {
                        discard_tail: false,
                    });
                }
                match decoder.finish() {
                    Ok(Some(batch)) => {
                        let batch_rows = batch.row_count();
                        let batch_bytes = batch.staged_bytes();
                        if let Err(budget_err) = admission.update_memory_and_rows(
                            decoder.buffered_bytes(),
                            batch_bytes,
                            batch_rows,
                        ) {
                            guard.abort();
                            admission.release();
                            write_copy_in_error(
                                socket,
                                Some(table_name),
                                budget_err.sqlstate(),
                                budget_err.message(),
                                None,
                            )?;
                            return Ok(CopyExecutionOutcome::Failed {
                                discard_tail: false,
                            });
                        }
                        let push_result = match batch {
                            CopyInDecodedBatch::Text(rows) => context.pg_copy_in_push_rows(rows),
                            CopyInDecodedBatch::Binary(rows) => {
                                context.pg_copy_in_push_binary_rows(rows)
                            }
                        };
                        if let Err(error) = push_result {
                            guard.abort();
                            admission.release();
                            write_copy_in_error(
                                socket,
                                Some(table_name),
                                sqlstate(&error),
                                &error.to_string(),
                                None,
                            )?;
                            return Ok(CopyExecutionOutcome::Failed {
                                discard_tail: false,
                            });
                        }
                        #[cfg(test)]
                        {
                            staged_rows += batch_rows;
                        }
                    }
                    Ok(None) => {
                        let _ = admission.update_memory_and_rows(decoder.buffered_bytes(), 0, 0);
                    }
                    Err(error) => {
                        if error.state == "54000" {
                            admission.record_rejection();
                        }
                        guard.abort();
                        admission.release();
                        write_copy_in_error(
                            socket,
                            Some(table_name),
                            error.state,
                            &error.message,
                            None,
                        )?;
                        return Ok(CopyExecutionOutcome::Failed {
                            discard_tail: false,
                        });
                    }
                }
                #[cfg(test)]
                maybe_pause_copy_in(CopyInBarrierPoint::BeforeFinish, table_name, staged_rows);
                if is_shutdown() {
                    guard.abort();
                    admission.release();
                    return Ok(CopyExecutionOutcome::Terminate);
                }
                if cancel.is_cancelled() {
                    guard.abort();
                    admission.release();
                    write_copy_in_error(
                        socket,
                        Some(table_name),
                        "57014",
                        "canceling statement due to user request",
                        None,
                    )?;
                    return Ok(CopyExecutionOutcome::Failed {
                        discard_tail: false,
                    });
                }
                guard.disarm();
                match context.pg_copy_in_finish() {
                    Ok(count) => {
                        #[cfg(test)]
                        maybe_pause_copy_in(
                            CopyInBarrierPoint::AfterFinishBeforeComplete,
                            table_name,
                            count,
                        );
                        admission.release();
                        let complete = format!("COPY {count}\0");
                        write_copy_in_frame(socket, b'C', complete.as_bytes())?;
                        return Ok(CopyExecutionOutcome::Completed { copied_rows: count });
                    }
                    Err(error) => {
                        admission.release();
                        let state = sqlstate(&error);
                        let message = if state == "57014" {
                            "canceling statement due to user request".to_owned()
                        } else {
                            error.to_string()
                        };
                        write_copy_in_error(socket, Some(table_name), state, &message, None)?;
                        return Ok(CopyExecutionOutcome::Failed {
                            discard_tail: false,
                        });
                    }
                }
            }
            b'f' => {
                guard.abort();
                admission.release();
                let Some(reason_bytes) = body.strip_suffix(&[0]) else {
                    write_copy_in_error(
                        socket,
                        Some(table_name),
                        "08P01",
                        "CopyFail message must be NUL-terminated",
                        None,
                    )?;
                    return Ok(CopyExecutionOutcome::Failed {
                        discard_tail: false,
                    });
                };
                if reason_bytes.contains(&0) {
                    write_copy_in_error(
                        socket,
                        Some(table_name),
                        "08P01",
                        "CopyFail message contains embedded NUL",
                        None,
                    )?;
                    return Ok(CopyExecutionOutcome::Failed {
                        discard_tail: false,
                    });
                }
                let Ok(reason) = std::str::from_utf8(reason_bytes) else {
                    write_copy_in_error(
                        socket,
                        Some(table_name),
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\"",
                        None,
                    )?;
                    return Ok(CopyExecutionOutcome::Failed {
                        discard_tail: false,
                    });
                };
                let message = if reason.is_empty() {
                    "COPY from stdin failed".to_owned()
                } else {
                    format!("COPY from stdin failed: {reason}")
                };
                write_copy_in_error(socket, Some(table_name), "57014", &message, None)?;
                return Ok(CopyExecutionOutcome::Failed {
                    discard_tail: false,
                });
            }
            b'H' | b'S' if body.is_empty() => {
                // Flush and Sync are ignored during active COPY IN (PG 18 §54.2.6).
                continue;
            }
            b'Q' | b'P' | b'B' | b'D' | b'E' | b'C' | b'H' | b'S' | b'X' | b'F' => {
                guard.abort();
                admission.release();
                write_copy_in_error(
                    socket,
                    Some(table_name),
                    "08P01",
                    "unexpected message type during COPY FROM",
                    None,
                )?;
                return Ok(CopyExecutionOutcome::Failed {
                    discard_tail: false,
                });
            }
            _ => {
                // Unknown frontend message tags cannot be trusted to stay
                // synchronized; abort COPY IN and close with FATAL 08P01.
                guard.abort();
                admission.release();
                return Err(invalid("unexpected message type during COPY FROM"));
            }
        }
    }
}

pub(crate) const DEFAULT_COPY_OUT_BATCH_ROWS: usize = 64;
pub(crate) const DEFAULT_MAX_COPY_OUT_ROW_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_COPY_OUT_FRAME_BYTES: usize = DEFAULT_MAX_COPY_OUT_ROW_BYTES + 4;
pub(crate) const DEFAULT_MAX_COPY_OUT_FIELDS: usize = 1_600;
pub(crate) const DEFAULT_MAX_COPY_OUT_TOTAL_OUTPUT_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_COPY_OUT_BUFFERED_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_CONCURRENT_COPY_OUT: usize = 64;
pub(crate) const DEFAULT_MAX_GLOBAL_COPY_OUT_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const DEFAULT_COPY_OUT_WRITE_STALL_DURATION: Duration = Duration::from_secs(10);
pub(crate) const DEFAULT_COPY_OUT_TOTAL_DURATION: Duration = Duration::from_secs(300);

const COPY_OUT_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_COPY_OUT_ERROR_DIAGNOSTIC_BYTES: usize = 512;

/// Frozen PostgreSQL COPY OUT cumulative output, single-row/frame, pending-send
/// buffer, slow-read backpressure, and deadline budget specification
/// (`pg18-lifecycle-task36-v1`). These are local AsterSQL server limits (not
/// universal PostgreSQL protocol constants); every dimension records its exact
/// unit, scope, enforcement stage, and symmetric reclaim convergence deadline.
/// Logical COPY rows are never arbitrarily split to satisfy a budget; oversized
/// rows or frames are rejected cleanly before allocation/emission.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgFrozenCopyOutBudgetSpec {
    pub(crate) policy_version: &'static str,
    /// Maximum single `CopyData` (`d`) wire frame length `L` (bytes, includes
    /// 4-byte length word; per-frame scope, pre-alloc/pre-send reject without
    /// splitting logical COPY rows).
    pub(crate) max_frame_bytes: usize,
    /// Maximum single logical encoded row / header / trailer payload bytes
    /// (bytes, per-row scope, pre-alloc reject without splitting rows).
    pub(crate) max_row_bytes: usize,
    /// Maximum column/field count per COPY OUT statement or row (count,
    /// pre-`H` admission and per-row encode reject).
    pub(crate) max_fields: usize,
    /// Maximum cumulative `CopyData` payload bytes emitted across a single
    /// COPY OUT stream including CSV header and binary header/trailer (bytes,
    /// per-stream scope, rejected at clean frame boundary before sending).
    pub(crate) max_total_output_bytes: usize,
    /// Maximum number of rows fetched per bounded table scan batch (rows).
    pub(crate) max_batch_rows: usize,
    /// Maximum tracked in-flight + batch buffered pending-send bytes per COPY
    /// OUT stream (bytes, per-stream scope, checked before frame send).
    pub(crate) max_buffered_bytes: usize,
    /// Maximum concurrent active COPY OUT sessions across the server (count,
    /// pre-`H` admission reject).
    pub(crate) max_concurrent_copy_out: usize,
    /// Maximum combined in-flight + batch buffered pending-send bytes across
    /// all active COPY OUT sessions (bytes, global scope).
    pub(crate) max_global_buffered_bytes: usize,
    /// Maximum duration a single frame write/flush may stall under slow-reader
    /// TCP backpressure before aborting and closing cleanly (ms).
    pub(crate) max_write_stall_duration_ms: u64,
    /// Maximum total wall-clock duration from COPY OUT start until completion
    /// (ms, enforced even under continuous positive-rate slow reads).
    pub(crate) max_total_duration_ms: u64,
    /// Minimum single frame write blocking duration counted as an observed
    /// OS-level blocked-send stall event (ms).
    pub(crate) blocked_send_observation_threshold_ms: u64,
    /// Frozen fixed positive slow-read client rate used for slow-read
    /// pause-resume measurement and regression (bytes/sec).
    pub(crate) slow_read_rate_bytes_per_sec: usize,
    /// Frozen client pause hold duration during the real blocked-send barrier
    /// (ms; proves kernel send-buffer backpressure while recovering cleanly).
    pub(crate) pause_resume_hold_ms: u64,
    /// Maximum convergence deadline for releasing COPY OUT admission,
    /// buffered/in-flight accounting, scan/query guards, locks, socket,
    /// context, and worker resources on any exit path (ms, global scope).
    pub(crate) resource_reclaim_deadline_ms: u64,
}

#[allow(dead_code)]
pub(crate) const PG_FROZEN_COPY_OUT_BUDGET_SPEC: PgFrozenCopyOutBudgetSpec =
    PgFrozenCopyOutBudgetSpec {
        policy_version: "pg18-lifecycle-task36-v1",
        max_frame_bytes: DEFAULT_MAX_COPY_OUT_FRAME_BYTES,
        max_row_bytes: DEFAULT_MAX_COPY_OUT_ROW_BYTES,
        max_fields: DEFAULT_MAX_COPY_OUT_FIELDS,
        max_total_output_bytes: DEFAULT_MAX_COPY_OUT_TOTAL_OUTPUT_BYTES,
        max_batch_rows: DEFAULT_COPY_OUT_BATCH_ROWS,
        max_buffered_bytes: DEFAULT_MAX_COPY_OUT_BUFFERED_BYTES,
        max_concurrent_copy_out: DEFAULT_MAX_CONCURRENT_COPY_OUT,
        max_global_buffered_bytes: DEFAULT_MAX_GLOBAL_COPY_OUT_BYTES,
        max_write_stall_duration_ms: 10_000,
        max_total_duration_ms: 300_000,
        blocked_send_observation_threshold_ms:
            crate::pg_result::PG_FROZEN_SLOW_READ_BUDGET_SPEC
                .blocked_send_observation_threshold_ms,
        slow_read_rate_bytes_per_sec:
            crate::pg_result::PG_FROZEN_SLOW_READ_BUDGET_SPEC.slow_read_rate_bytes_per_sec,
        pause_resume_hold_ms:
            crate::pg_result::PG_FROZEN_SLOW_READ_BUDGET_SPEC.pause_resume_hold_ms,
        resource_reclaim_deadline_ms:
            crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.resource_reclaim_deadline_ms,
    };

/// Frozen AsterSQL server-side resource budget policy for COPY OUT admission,
/// bounded batch scanning, per-row/frame encoding, backpressure buffering, and
/// write/total deadlines. These are local AsterSQL server limits (not universal
/// PostgreSQL protocol constants); each dimension is enforced before unbounded
/// allocation or sending a frame and released symmetrically on every exit path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CopyOutBudget {
    /// Maximum single `CopyData` (`d`) wire frame length `L` (includes 4-byte
    /// length word, excludes 1-byte tag). Enforced before wire frame emission
    /// without arbitrarily splitting logical rows.
    pub(crate) max_frame_bytes: usize,
    /// Maximum single logical encoded row / header / trailer payload bytes.
    /// Enforced incrementally before/during encoder allocation.
    pub(crate) max_row_bytes: usize,
    /// Maximum column/field count per COPY OUT statement or output row.
    pub(crate) max_fields: usize,
    /// Maximum cumulative `CopyData` payload bytes emitted across a single
    /// COPY OUT stream (including CSV header and binary header/trailer).
    pub(crate) max_total_output_bytes: usize,
    /// Maximum number of rows fetched per bounded table scan batch.
    pub(crate) max_batch_rows: usize,
    /// Maximum tracked in-flight + buffered bytes (current scanned batch plus
    /// encoded wire frame awaiting socket flush) per COPY OUT stream.
    pub(crate) max_buffered_bytes: usize,
    /// Maximum concurrent active COPY OUT sessions admitted on this server.
    pub(crate) max_concurrent_copy_out: usize,
    /// Maximum combined in-flight + buffered bytes across all active COPY OUT
    /// sessions on this server.
    pub(crate) max_global_buffered_bytes: usize,
    /// Maximum duration a single frame write/flush may stall under slow-reader
    /// TCP backpressure before aborting and closing cleanly.
    pub(crate) max_write_stall_duration: Duration,
    /// Maximum total wall-clock duration from COPY OUT start until completion.
    pub(crate) max_total_duration: Duration,
}

impl Default for CopyOutBudget {
    fn default() -> Self {
        Self {
            max_frame_bytes: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_frame_bytes,
            max_row_bytes: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_row_bytes,
            max_fields: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_fields,
            max_total_output_bytes: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_total_output_bytes,
            max_batch_rows: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_batch_rows,
            max_buffered_bytes: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_buffered_bytes,
            max_concurrent_copy_out: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_concurrent_copy_out,
            max_global_buffered_bytes: PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_global_buffered_bytes,
            max_write_stall_duration: Duration::from_millis(
                PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_write_stall_duration_ms,
            ),
            max_total_duration: Duration::from_millis(
                PG_FROZEN_COPY_OUT_BUDGET_SPEC.max_total_duration_ms,
            ),
        }
    }
}

/// Point-in-time snapshot of server-wide COPY OUT resource accounting.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyOutAccountingSnapshot {
    pub(crate) active_sessions: usize,
    pub(crate) active_buffered_bytes: usize,
    pub(crate) active_in_flight_bytes: usize,
    pub(crate) active_output_bytes: usize,
    pub(crate) active_rows_emitted: u64,
    pub(crate) peak_sessions: usize,
    pub(crate) peak_buffered_bytes: usize,
    pub(crate) peak_in_flight_bytes: usize,
    pub(crate) peak_output_bytes: usize,
    pub(crate) admitted_total: u64,
    pub(crate) rejected_total: u64,
    pub(crate) write_backpressure_events: u64,
    pub(crate) active_writing_frames: usize,
    pub(crate) active_writing_partial_frames: usize,
    pub(crate) current_write_stall_nanos: u64,
    pub(crate) peak_write_stall_nanos: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyOutBudgetError {
    TooManyConcurrent,
    FieldsExceeded,
    RowBytesExceeded,
    FrameBytesExceeded,
    TotalOutputBytesExceeded,
    BufferedMemoryExceeded,
    GlobalMemoryExceeded,
    TotalDurationExceeded,
}

impl CopyOutBudgetError {
    pub(crate) fn sqlstate(self) -> &'static str {
        match self {
            Self::TooManyConcurrent => "53300",
            Self::BufferedMemoryExceeded | Self::GlobalMemoryExceeded => "53200",
            Self::FieldsExceeded
            | Self::RowBytesExceeded
            | Self::FrameBytesExceeded
            | Self::TotalOutputBytesExceeded => "54000",
            Self::TotalDurationExceeded => "57014",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::TooManyConcurrent => "too many concurrent COPY OUT operations",
            Self::FieldsExceeded => "COPY output column count exceeds maximum allowed fields",
            Self::RowBytesExceeded => "COPY OUT row exceeds maximum allowed length",
            Self::FrameBytesExceeded => "COPY OUT frame exceeds maximum allowed length",
            Self::TotalOutputBytesExceeded => "COPY output exceeds maximum allowed total bytes",
            Self::BufferedMemoryExceeded => "COPY OUT buffered memory budget exceeded",
            Self::GlobalMemoryExceeded => "global COPY OUT memory budget exceeded",
            Self::TotalDurationExceeded => "COPY output total deadline exceeded",
        }
    }
}

struct CopyOutResourceState {
    budget: CopyOutBudget,
    active_sessions: usize,
    active_buffered_bytes: usize,
    active_in_flight_bytes: usize,
    active_output_bytes: usize,
    active_rows_emitted: u64,
    peak_sessions: usize,
    peak_buffered_bytes: usize,
    peak_in_flight_bytes: usize,
    peak_output_bytes: usize,
    admitted_total: u64,
    rejected_total: u64,
    write_backpressure_events: u64,
    next_frame_write_id: u64,
    active_frame_writes: Vec<(u64, Instant, bool)>,
    peak_write_stall_nanos: u64,
}

/// Server-scoped admission controller and symmetric resource accountant for
/// active COPY OUT transfers.
pub(crate) struct CopyOutResourceTracker {
    state: Mutex<CopyOutResourceState>,
}

impl Default for CopyOutResourceTracker {
    fn default() -> Self {
        Self::new(CopyOutBudget::default())
    }
}

impl CopyOutResourceTracker {
    pub(crate) fn new(budget: CopyOutBudget) -> Self {
        Self {
            state: Mutex::new(CopyOutResourceState {
                budget,
                active_sessions: 0,
                active_buffered_bytes: 0,
                active_in_flight_bytes: 0,
                active_output_bytes: 0,
                active_rows_emitted: 0,
                peak_sessions: 0,
                peak_buffered_bytes: 0,
                peak_in_flight_bytes: 0,
                peak_output_bytes: 0,
                admitted_total: 0,
                rejected_total: 0,
                write_backpressure_events: 0,
                next_frame_write_id: 1,
                active_frame_writes: Vec::new(),
                peak_write_stall_nanos: 0,
            }),
        }
    }

    pub(crate) fn budget(&self) -> CopyOutBudget {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .budget
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> CopyOutAccountingSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let active_writing_frames = state.active_frame_writes.len();
        let active_writing_partial_frames = state
            .active_frame_writes
            .iter()
            .filter(|(_, _, partial)| *partial)
            .count();
        let current_write_stall_nanos = state
            .active_frame_writes
            .iter()
            .map(|(_, started, _)| {
                u64::try_from(now.saturating_duration_since(*started).as_nanos()).unwrap_or(u64::MAX)
            })
            .max()
            .unwrap_or(0);
        CopyOutAccountingSnapshot {
            active_sessions: state.active_sessions,
            active_buffered_bytes: state.active_buffered_bytes,
            active_in_flight_bytes: state.active_in_flight_bytes,
            active_output_bytes: state.active_output_bytes,
            active_rows_emitted: state.active_rows_emitted,
            peak_sessions: state.peak_sessions,
            peak_buffered_bytes: state.peak_buffered_bytes,
            peak_in_flight_bytes: state.peak_in_flight_bytes,
            peak_output_bytes: state.peak_output_bytes,
            admitted_total: state.admitted_total,
            rejected_total: state.rejected_total,
            write_backpressure_events: state.write_backpressure_events,
            active_writing_frames,
            active_writing_partial_frames,
            current_write_stall_nanos,
            peak_write_stall_nanos: state.peak_write_stall_nanos.max(current_write_stall_nanos),
        }
    }

    pub(crate) fn record_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.rejected_total = state.rejected_total.saturating_add(1);
    }

    pub(crate) fn record_backpressure_event(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.write_backpressure_events = state.write_backpressure_events.saturating_add(1);
    }

    pub(crate) fn try_admit(
        self: &Arc<Self>,
        budget: CopyOutBudget,
    ) -> Result<CopyOutAdmissionGuard, CopyOutBudgetError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active_sessions >= budget.max_concurrent_copy_out {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::TooManyConcurrent);
        }
        state.active_sessions += 1;
        state.peak_sessions = state.peak_sessions.max(state.active_sessions);
        state.admitted_total = state.admitted_total.saturating_add(1);
        Ok(CopyOutAdmissionGuard {
            tracker: Arc::clone(self),
            budget,
            released: false,
            held_batch_bytes: 0,
            held_in_flight_bytes: 0,
            held_output_bytes: 0,
            held_rows_emitted: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn install_budget_for_test(
        self: &Arc<Self>,
        budget: CopyOutBudget,
    ) -> CopyOutBudgetGuard {
        let previous = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut state.budget, budget)
        };
        CopyOutBudgetGuard {
            tracker: Arc::clone(self),
            previous,
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_peaks_for_test(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_sessions = state.active_sessions;
        state.peak_buffered_bytes = state.active_buffered_bytes;
        state.peak_in_flight_bytes = state.active_in_flight_bytes;
        state.peak_output_bytes = state.active_output_bytes;
        state.write_backpressure_events = 0;
        state.peak_write_stall_nanos = 0;
    }
}

#[cfg(test)]
pub(crate) struct CopyOutBudgetGuard {
    tracker: Arc<CopyOutResourceTracker>,
    previous: CopyOutBudget,
}

#[cfg(test)]
impl Drop for CopyOutBudgetGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.budget = self.previous;
    }
}

/// RAII resource lease for an admitted COPY OUT transfer. Every buffered,
/// in-flight, and cumulative byte reservation is released symmetrically on
/// completion, error, cancellation, disconnect, write stall, or shutdown.
pub(crate) struct CopyOutAdmissionGuard {
    tracker: Arc<CopyOutResourceTracker>,
    budget: CopyOutBudget,
    released: bool,
    held_batch_bytes: usize,
    held_in_flight_bytes: usize,
    held_output_bytes: usize,
    held_rows_emitted: u64,
}

impl CopyOutAdmissionGuard {
    pub(crate) fn budget(&self) -> CopyOutBudget {
        self.budget
    }

    pub(crate) fn record_rejection(&self) {
        self.tracker.record_rejection();
    }

    pub(crate) fn record_backpressure_event(&self) {
        self.tracker.record_backpressure_event();
    }

    fn begin_frame_write(&self) -> CopyOutFrameWriteGuard {
        let started = Instant::now();
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_frame_write_id;
        state.next_frame_write_id = state.next_frame_write_id.wrapping_add(1);
        state.active_frame_writes.push((id, started, false));
        CopyOutFrameWriteGuard {
            tracker: Arc::clone(&self.tracker),
            id,
            started,
            partial: false,
        }
    }

    /// Reserve cumulative `CopyData` (`d`) payload bytes (and emitted data row
    /// count) before writing a frame to the wire.
    pub(crate) fn reserve_output_bytes(
        &mut self,
        added_bytes: usize,
        added_rows: u64,
    ) -> Result<(), CopyOutBudgetError> {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(next_output) = self.held_output_bytes.checked_add(added_bytes) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::TotalOutputBytesExceeded);
        };
        if next_output > self.budget.max_total_output_bytes {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::TotalOutputBytesExceeded);
        }
        self.held_output_bytes = next_output;
        self.held_rows_emitted = self.held_rows_emitted.saturating_add(added_rows);
        state.active_output_bytes = state.active_output_bytes.saturating_add(added_bytes);
        state.peak_output_bytes = state.peak_output_bytes.max(state.active_output_bytes);
        state.active_rows_emitted = state.active_rows_emitted.saturating_add(added_rows);
        Ok(())
    }

    /// Atomically reconcile this session's remaining batch row bytes and
    /// current in-flight wire frame bytes against both per-session and
    /// server-wide COPY OUT memory budgets.
    pub(crate) fn update_buffered_bytes(
        &mut self,
        new_batch_bytes: usize,
        new_in_flight_bytes: usize,
    ) -> Result<(), CopyOutBudgetError> {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(next_session_buf) = new_batch_bytes.checked_add(new_in_flight_bytes) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::BufferedMemoryExceeded);
        };
        if next_session_buf > self.budget.max_buffered_bytes {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::BufferedMemoryExceeded);
        }
        let old_session_buf = self
            .held_batch_bytes
            .saturating_add(self.held_in_flight_bytes);
        let base_global_buf = state.active_buffered_bytes.saturating_sub(old_session_buf);
        let Some(next_global_buf) = base_global_buf.checked_add(next_session_buf) else {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::GlobalMemoryExceeded);
        };
        if next_global_buf > self.budget.max_global_buffered_bytes {
            state.rejected_total = state.rejected_total.saturating_add(1);
            return Err(CopyOutBudgetError::GlobalMemoryExceeded);
        }
        state.active_buffered_bytes = next_global_buf;
        state.peak_buffered_bytes = state.peak_buffered_bytes.max(next_global_buf);
        let next_global_in_flight = state
            .active_in_flight_bytes
            .saturating_sub(self.held_in_flight_bytes)
            .saturating_add(new_in_flight_bytes);
        state.active_in_flight_bytes = next_global_in_flight;
        state.peak_in_flight_bytes = state.peak_in_flight_bytes.max(next_global_in_flight);
        self.held_batch_bytes = new_batch_bytes;
        self.held_in_flight_bytes = new_in_flight_bytes;
        Ok(())
    }

    /// Release the currently tracked in-flight wire frame bytes once the frame
    /// has been flushed to the socket (or aborted before send).
    pub(crate) fn clear_in_flight_bytes(&mut self) {
        if self.released || self.held_in_flight_bytes == 0 {
            return;
        }
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(state.active_buffered_bytes >= self.held_in_flight_bytes);
        debug_assert!(state.active_in_flight_bytes >= self.held_in_flight_bytes);
        state.active_buffered_bytes = state
            .active_buffered_bytes
            .saturating_sub(self.held_in_flight_bytes);
        state.active_in_flight_bytes = state
            .active_in_flight_bytes
            .saturating_sub(self.held_in_flight_bytes);
        self.held_in_flight_bytes = 0;
    }

    /// Release both batch and in-flight buffered bytes between batches or on
    /// exit.
    pub(crate) fn clear_buffered_bytes(&mut self) {
        if self.released {
            return;
        }
        let held_total = self
            .held_batch_bytes
            .saturating_add(self.held_in_flight_bytes);
        if held_total == 0 {
            return;
        }
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(state.active_buffered_bytes >= held_total);
        debug_assert!(state.active_in_flight_bytes >= self.held_in_flight_bytes);
        state.active_buffered_bytes = state.active_buffered_bytes.saturating_sub(held_total);
        state.active_in_flight_bytes = state
            .active_in_flight_bytes
            .saturating_sub(self.held_in_flight_bytes);
        self.held_batch_bytes = 0;
        self.held_in_flight_bytes = 0;
    }

    pub(crate) fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held_buf = self
            .held_batch_bytes
            .saturating_add(self.held_in_flight_bytes);
        debug_assert!(state.active_sessions >= 1);
        debug_assert!(state.active_buffered_bytes >= held_buf);
        debug_assert!(state.active_in_flight_bytes >= self.held_in_flight_bytes);
        debug_assert!(state.active_output_bytes >= self.held_output_bytes);
        debug_assert!(state.active_rows_emitted >= self.held_rows_emitted);
        state.active_sessions = state.active_sessions.saturating_sub(1);
        state.active_buffered_bytes = state.active_buffered_bytes.saturating_sub(held_buf);
        state.active_in_flight_bytes = state
            .active_in_flight_bytes
            .saturating_sub(self.held_in_flight_bytes);
        state.active_output_bytes = state
            .active_output_bytes
            .saturating_sub(self.held_output_bytes);
        state.active_rows_emitted = state
            .active_rows_emitted
            .saturating_sub(self.held_rows_emitted);
        self.held_batch_bytes = 0;
        self.held_in_flight_bytes = 0;
        self.held_output_bytes = 0;
        self.held_rows_emitted = 0;
    }
}

impl Drop for CopyOutAdmissionGuard {
    fn drop(&mut self) {
        self.release();
    }
}

struct CopyOutFrameWriteGuard {
    tracker: Arc<CopyOutResourceTracker>,
    id: u64,
    started: Instant,
    partial: bool,
}

impl CopyOutFrameWriteGuard {
    fn mark_progress(&mut self, partial: bool) {
        if partial && !self.partial {
            self.partial = true;
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = state
                .active_frame_writes
                .iter_mut()
                .find(|(id, _, _)| *id == self.id)
            {
                entry.2 = true;
            }
        }
    }
}

impl Drop for CopyOutFrameWriteGuard {
    fn drop(&mut self) {
        let elapsed = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = state
            .active_frame_writes
            .iter()
            .position(|(id, _, _)| *id == self.id)
        {
            state.active_frame_writes.swap_remove(pos);
        }
        state.peak_write_stall_nanos = state.peak_write_stall_nanos.max(elapsed);
    }
}

fn check_copy_out_payload_len(
    payload_len: usize,
    max_row_bytes: usize,
    max_frame_bytes: usize,
) -> Result<(), CopyError> {
    if payload_len > max_row_bytes {
        return Err(CopyError::new(
            CopyOutBudgetError::RowBytesExceeded.sqlstate(),
            CopyOutBudgetError::RowBytesExceeded.message(),
            None,
        ));
    }
    let frame_len = payload_len.checked_add(4);
    let overflow_u32 = frame_len.and_then(|l| u32::try_from(l).ok()).is_none();
    if overflow_u32 || frame_len.is_none_or(|l| l > max_frame_bytes) {
        return Err(CopyError::new(
            CopyOutBudgetError::FrameBytesExceeded.sqlstate(),
            CopyOutBudgetError::FrameBytesExceeded.message(),
            None,
        ));
    }
    Ok(())
}

fn estimate_copy_out_value_bytes(value: &crate::conn::Value) -> usize {
    match value {
        crate::conn::Value::Null => 0,
        crate::conn::Value::Bytes(b) => b.len(),
        crate::conn::Value::Text(s) => s.len(),
        crate::conn::Value::Signed(_)
        | crate::conn::Value::Unsigned(_)
        | crate::conn::Value::Float(_) => 8,
    }
}

fn estimate_copy_out_row_bytes(row: &[crate::conn::Value]) -> usize {
    let mut total = 0usize;
    for value in row {
        total = total.saturating_add(estimate_copy_out_value_bytes(value));
    }
    total
}

fn estimate_copy_out_batch_bytes(rows: &[Vec<crate::conn::Value>]) -> usize {
    let mut total = 0usize;
    for row in rows {
        total = total.saturating_add(estimate_copy_out_row_bytes(row));
    }
    total
}

/// Ensure COPY OUT error diagnostics never leak SCRAM credentials or unbounded
/// row payloads while preserving canonical PostgreSQL error messages intact.
pub(crate) fn sanitize_copy_out_error_message(message: &str) -> std::borrow::Cow<'_, str> {
    let redacted = astersql_privilege_privileges::pg_scram_sql_for_observation(message);
    if redacted.len() <= MAX_COPY_OUT_ERROR_DIAGNOSTIC_BYTES {
        return std::borrow::Cow::Borrowed(redacted);
    }
    let mut end = MAX_COPY_OUT_ERROR_DIAGNOSTIC_BYTES;
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = redacted[..end].to_owned();
    truncated.push_str("...");
    std::borrow::Cow::Owned(truncated)
}

fn write_copy_out_error<S: Write>(
    socket: &mut S,
    state: &str,
    message: &str,
) -> io::Result<()> {
    let safe = sanitize_copy_out_error_message(message);
    write_error(socket, "ERROR", state, safe.as_ref())
}

#[cfg(test)]
static COPY_OUT_TABLE_OPEN_GUARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static COPY_OUT_QUERY_OPEN_GUARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn copy_out_open_table_guards_for_test() -> usize {
    COPY_OUT_TABLE_OPEN_GUARDS.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
pub(crate) fn copy_out_open_query_guards_for_test() -> usize {
    COPY_OUT_QUERY_OPEN_GUARDS.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) enum CopyOutFaultKind {
    Read {
        state: &'static str,
        message: String,
    },
    Encode {
        state: &'static str,
        message: String,
    },
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyOutFaultPoint {
    BeforeH,
    AfterRows(u64),
}

#[cfg(test)]
struct CopyOutFaultState {
    target_table: Option<String>,
    point: CopyOutFaultPoint,
    kind: CopyOutFaultKind,
}

#[cfg(test)]
static COPY_OUT_FAULT: std::sync::Mutex<Option<CopyOutFaultState>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyOutFaultGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyOutFaultGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_OUT_FAULT.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot COPY OUT fault at a real read or encoding
/// boundary without replacing real row sources.
#[cfg(test)]
pub(crate) fn install_copy_out_fault(
    target_table: Option<&str>,
    point: CopyOutFaultPoint,
    kind: CopyOutFaultKind,
) -> CopyOutFaultGuard {
    let mut slot = COPY_OUT_FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyOutFaultState {
        target_table: target_table.map(str::to_ascii_lowercase),
        point,
        kind,
    });
    CopyOutFaultGuard { _private: () }
}

#[cfg(test)]
fn take_copy_out_fault(
    table_name: Option<&str>,
    at_before_h: bool,
    copied_rows: u64,
    want_read: bool,
) -> Option<(&'static str, String)> {
    let mut slot = COPY_OUT_FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = slot.as_ref().is_some_and(|state| {
        let target_ok = match (&state.target_table, table_name) {
            (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
            (None, None) => true,
            _ => false,
        };
        let point_ok = match state.point {
            CopyOutFaultPoint::BeforeH => at_before_h,
            CopyOutFaultPoint::AfterRows(n) => !at_before_h && copied_rows >= n,
        };
        let kind_ok = match state.kind {
            CopyOutFaultKind::Read { .. } => want_read,
            CopyOutFaultKind::Encode { .. } => !want_read,
        };
        target_ok && point_ok && kind_ok
    });
    if !matches {
        return None;
    }
    match slot.take().unwrap().kind {
        CopyOutFaultKind::Read { state, message } | CopyOutFaultKind::Encode { state, message } => {
            Some((state, message))
        }
    }
}

#[cfg(test)]
struct CopyOutScanBarrierState {
    target_table: Option<String>,
    pause_after_batch: usize,
    entered: std::sync::mpsc::SyncSender<u64>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static COPY_OUT_SCAN_BARRIER: std::sync::Mutex<Option<CopyOutScanBarrierState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyOutScanBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyOutScanBarrierGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_OUT_SCAN_BARRIER.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot COPY OUT scan barrier that pauses after
/// `pause_after_batch` real storage batches have been read and written to the
/// client socket, before the next batch is scanned from the pinned snapshot.
#[cfg(test)]
pub(crate) fn install_copy_out_scan_barrier(
    target_table: Option<&str>,
    pause_after_batch: usize,
) -> (
    CopyOutScanBarrierGuard,
    std::sync::mpsc::Receiver<u64>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = COPY_OUT_SCAN_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyOutScanBarrierState {
        target_table: target_table.map(str::to_ascii_lowercase),
        pause_after_batch,
        entered: entered_tx,
        release: release_rx,
    });
    (
        CopyOutScanBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[inline]
fn is_copy_out_shutdown(shutdown: Option<&AtomicBool>) -> bool {
    shutdown.is_some_and(|flag| flag.load(Ordering::Acquire))
}

#[cfg(test)]
fn maybe_pause_copy_out_scan(
    socket: &mut PgTransport,
    table_name: Option<&str>,
    batch_index: usize,
    copied_rows: u64,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
) -> io::Result<()> {
    let pending = {
        let mut slot = COPY_OUT_SCAN_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.pause_after_batch == batch_index
                && match (&state.target_table, table_name) {
                    (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
                    (None, None) => true,
                    _ => false,
                }
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        if let Err(err) = socket.flush() {
            socket.mark_framing_broken();
            if is_copy_out_shutdown(shutdown) {
                return Ok(());
            }
            return Err(err);
        }
        let _ = state.entered.send(copied_rows);
        loop {
            if is_copy_out_shutdown(shutdown) || cancel.is_cancelled() || !socket.is_peer_alive() {
                break;
            }
            match state.release.recv_timeout(COPY_OUT_CANCEL_POLL_INTERVAL) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyOutBarrierPoint {
    /// Paused after `H` (and optional CSV header) has been flushed while the
    /// real COPY OUT scan/query guard is open, before reading the first batch.
    ActiveReadBeforeFirstBatch,
    /// Paused after `after_rows` real rows have been emitted and the next row
    /// has been read, cell-encoded, row-encoded, and accounted in
    /// `CopyOutAdmissionGuard` (`active_buffered_bytes > 0` and
    /// `active_in_flight_bytes > 0`), right before emitting its `d` frame.
    DuringRowEncode { after_rows: u64 },
    /// Paused after `after_rows` real rows have been encoded and flushed as
    /// complete `d` frames, before reading/encoding the next row.
    AfterRowEmitted { after_rows: u64 },
    /// Paused after the last real data row `d` has been sent and the read
    /// handle has closed, right before emitting any binary trailer / `c` / `C`.
    AfterLastRowBeforeCopyDone,
    /// Paused right after `CopyDone` (`c`) has been flushed to the wire,
    /// before emitting `CommandComplete` (`C`).
    AfterCopyDoneBeforeComplete,
}

#[cfg(test)]
struct CopyOutBarrierState {
    target_table: Option<String>,
    point: CopyOutBarrierPoint,
    entered: std::sync::mpsc::SyncSender<u64>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static COPY_OUT_BARRIER: std::sync::Mutex<Option<CopyOutBarrierState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyOutBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyOutBarrierGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_OUT_BARRIER.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot COPY OUT lifecycle barrier. The barrier
/// wakes promptly when `CancelRequest` cancels the active command or when the
/// caller signals `release`.
#[cfg(test)]
pub(crate) fn install_copy_out_barrier(
    target_table: Option<&str>,
    point: CopyOutBarrierPoint,
) -> (
    CopyOutBarrierGuard,
    std::sync::mpsc::Receiver<u64>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = COPY_OUT_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyOutBarrierState {
        target_table: target_table.map(str::to_ascii_lowercase),
        point,
        entered: entered_tx,
        release: release_rx,
    });
    (CopyOutBarrierGuard { _private: () }, entered_rx, release_tx)
}

#[cfg(test)]
fn maybe_pause_copy_out_barrier(
    socket: &mut PgTransport,
    table_name: Option<&str>,
    point: CopyOutBarrierPoint,
    copied_rows: u64,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
) -> io::Result<()> {
    let pending = {
        let mut slot = COPY_OUT_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.point == point
                && match (&state.target_table, table_name) {
                    (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
                    (None, None) => true,
                    _ => false,
                }
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        if let Err(err) = socket.flush() {
            socket.mark_framing_broken();
            if is_copy_out_shutdown(shutdown) {
                return Ok(());
            }
            return Err(err);
        }
        let _ = state.entered.send(copied_rows);
        loop {
            if is_copy_out_shutdown(shutdown) || cancel.is_cancelled() || !socket.is_peer_alive() {
                break;
            }
            match state.release.recv_timeout(COPY_OUT_CANCEL_POLL_INTERVAL) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyOutWriteFaultMode {
    /// Fail before any bytes of the matching frame are written to the socket.
    FailBeforeFirstByte { kind: io::ErrorKind },
    /// Write `prefix_bytes` (clamped to `1..frame.len()`) of the real encoded
    /// frame onto the TCP socket, flush it, mark framing broken, and return an
    /// `io::Error` of `kind` so the worker closes immediately without splicing
    /// `E`/`FATAL`/`c`/`C`/`Z`.
    FailAfterPartialPrefix {
        prefix_bytes: usize,
        kind: io::ErrorKind,
    },
}

#[cfg(test)]
struct CopyOutWriteFaultState {
    target_tag: u8,
    skip_matching_frames: u64,
    mode: CopyOutWriteFaultMode,
}

#[cfg(test)]
static COPY_OUT_WRITE_FAULT: std::sync::Mutex<Option<CopyOutWriteFaultState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyOutWriteFaultGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyOutWriteFaultGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_OUT_WRITE_FAULT.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot transport write failure at any COPY OUT
/// backend frame boundary (`H`, CSV header `d`, row `d`, binary `-1` trailer
/// `d`, `c`, `C`, or `E`) without mocking storage, queries, or transactions.
#[cfg(test)]
pub(crate) fn install_copy_out_write_fault(
    target_tag: u8,
    skip_matching_frames: u64,
    mode: CopyOutWriteFaultMode,
) -> CopyOutWriteFaultGuard {
    let mut slot = COPY_OUT_WRITE_FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyOutWriteFaultState {
        target_tag,
        skip_matching_frames,
        mode,
    });
    CopyOutWriteFaultGuard { _private: () }
}

#[cfg(test)]
pub(crate) fn maybe_inject_copy_out_write_fault(
    socket: &mut PgTransport,
    tag: u8,
    frame: &[u8],
    written: &mut usize,
) -> io::Result<()> {
    if *written != 0 {
        return Ok(());
    }
    let mode = {
        let mut slot = COPY_OUT_WRITE_FAULT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fire = if let Some(state) = slot.as_mut() {
            if state.target_tag != tag {
                false
            } else if state.skip_matching_frames > 0 {
                state.skip_matching_frames -= 1;
                false
            } else {
                true
            }
        } else {
            false
        };
        if fire {
            slot.take().map(|state| state.mode)
        } else {
            None
        }
    };
    let Some(mode) = mode else {
        return Ok(());
    };
    let kind = match mode {
        CopyOutWriteFaultMode::FailBeforeFirstByte { kind } => kind,
        CopyOutWriteFaultMode::FailAfterPartialPrefix { prefix_bytes, kind } => {
            let prefix = prefix_bytes.clamp(1, frame.len().saturating_sub(1).max(1));
            let _ = socket.write_all(&frame[..prefix]);
            let _ = socket.flush();
            *written = prefix;
            kind
        }
    };
    socket.mark_framing_broken();
    Err(io::Error::new(
        kind,
        "injected PostgreSQL COPY OUT frame write failure",
    ))
}

#[cfg(test)]
static COPY_OUT_WRITE_BUDGET_OVERRIDE: std::sync::Mutex<Option<Duration>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyOutWriteBudgetGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyOutWriteBudgetGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_OUT_WRITE_BUDGET_OVERRIDE.lock() {
            *slot = None;
        }
    }
}

/// Override the per-frame COPY OUT write budget in tests so write-timeout
/// cleanup can be exercised deterministically without waiting for
/// `PG_IO_TIMEOUT` (10s).
#[cfg(test)]
pub(crate) fn install_copy_out_write_budget_for_test(
    budget: Duration,
) -> CopyOutWriteBudgetGuard {
    let mut slot = COPY_OUT_WRITE_BUDGET_OVERRIDE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(budget);
    CopyOutWriteBudgetGuard { _private: () }
}

#[cfg(test)]
fn copy_out_write_budget_override_for_test() -> Option<Duration> {
    *COPY_OUT_WRITE_BUDGET_OVERRIDE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyOutWriteBlockMode {
    /// Block at a clean frame boundary (`written == 0`), where cancellation
    /// must remain recoverable (`E(57014)` + `Z` / `Sync`).
    CleanBoundary,
    /// Actually write `prefix_bytes` (clamped to `1..frame.len()`) of the
    /// real frame onto the TCP socket first, flush it, then block on the
    /// remainder; cancellation must close without splicing `E`/`FATAL`/`c`/`C`.
    PartialFrame { prefix_bytes: usize },
}

#[cfg(test)]
struct CopyOutWriteBlockState {
    target_tag: u8,
    skip_matching_frames: u64,
    mode: CopyOutWriteBlockMode,
    entered: std::sync::mpsc::SyncSender<usize>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static COPY_OUT_WRITE_BLOCK: std::sync::Mutex<Option<CopyOutWriteBlockState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CopyOutWriteBlockGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CopyOutWriteBlockGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = COPY_OUT_WRITE_BLOCK.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot blocked-send barrier inside
/// `write_message_cancellable`. The `entered` channel reports the exact number
/// of bytes of the blocked frame already written to the socket (`0` for
/// `CleanBoundary`, `> 0` for `PartialFrame`).
#[cfg(test)]
pub(crate) fn install_copy_out_write_block(
    target_tag: u8,
    skip_matching_frames: u64,
    mode: CopyOutWriteBlockMode,
) -> (
    CopyOutWriteBlockGuard,
    std::sync::mpsc::Receiver<usize>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = COPY_OUT_WRITE_BLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CopyOutWriteBlockState {
        target_tag,
        skip_matching_frames,
        mode,
        entered: entered_tx,
        release: release_rx,
    });
    (
        CopyOutWriteBlockGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn maybe_block_copy_out_write(
    socket: &mut PgTransport,
    tag: u8,
    frame: &[u8],
    written: &mut usize,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    write_budget: Option<Duration>,
    started: std::time::Instant,
) -> io::Result<Option<CancellableWriteOutcome>> {
    if *written != 0 {
        return Ok(None);
    }
    let pending = {
        let mut slot = COPY_OUT_WRITE_BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fire = if let Some(state) = slot.as_mut() {
            if state.target_tag != tag {
                false
            } else if state.skip_matching_frames > 0 {
                state.skip_matching_frames -= 1;
                false
            } else {
                true
            }
        } else {
            false
        };
        if fire { slot.take() } else { None }
    };
    let Some(state) = pending else {
        return Ok(None);
    };

    let is_tls = socket.tls_state().is_some();
    if let CopyOutWriteBlockMode::PartialFrame { prefix_bytes } = state.mode {
        let prefix = prefix_bytes.clamp(1, frame.len().saturating_sub(1).max(1));
        if let Err(err) = socket.write_all(&frame[..prefix]).and_then(|()| socket.flush()) {
            socket.mark_framing_broken();
            if is_copy_out_shutdown(shutdown) {
                return Ok(Some(CancellableWriteOutcome::Shutdown));
            }
            return Err(err);
        }
        *written = prefix;
    } else if let Err(err) = socket.flush() {
        socket.mark_framing_broken();
        if is_copy_out_shutdown(shutdown) {
            return Ok(Some(CancellableWriteOutcome::Shutdown));
        }
        return Err(err);
    }

    let _ = state.entered.send(*written);

    loop {
        if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
            socket.mark_framing_broken();
            return Ok(Some(CancellableWriteOutcome::Shutdown));
        }
        if cancel.is_cancelled() {
            if *written == 0 && !is_tls {
                return Ok(Some(CancellableWriteOutcome::CancelledClean));
            }
            socket.mark_framing_broken();
            return Ok(Some(CancellableWriteOutcome::CancelledPartial));
        }
        if let Some(budget) = write_budget
            && started.elapsed() >= budget
        {
            socket.mark_framing_broken();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out writing PostgreSQL COPY OUT frame",
            ));
        }
        match state.release.recv_timeout(COPY_OUT_CANCEL_POLL_INTERVAL) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
}

/// PostgreSQL 18 text-format COPY OUT row encoder matching PG18
/// `CopyAttributeOutText`: escapes `\b`, `\f`, `\n`, `\r`, `\t`, `\v`, `\\`,
/// and any occurrence of `delimiter`, emits `null_bytes` verbatim for NULL,
/// validates outgoing bytes against `encoding`, preserves empty strings and
/// multi-byte UTF-8, and terminates each row with LF (`\n`) for
/// one-row-per-`CopyData` (`d`) framing without appending any script `\.` line.
pub(crate) struct CopyTextEncoder {
    delimiter: u8,
    null_bytes: Vec<u8>,
    encoding: CopyEncoding,
    max_row_bytes: usize,
    max_frame_bytes: usize,
    max_fields: usize,
}

impl CopyTextEncoder {
    pub(crate) fn new(delimiter: u8, null_bytes: Vec<u8>) -> Self {
        Self {
            delimiter,
            null_bytes,
            encoding: CopyEncoding::Utf8,
            max_row_bytes: DEFAULT_MAX_COPY_OUT_ROW_BYTES,
            max_frame_bytes: DEFAULT_MAX_COPY_OUT_FRAME_BYTES,
            max_fields: DEFAULT_MAX_COPY_OUT_FIELDS,
        }
    }

    pub(crate) fn with_encoding(mut self, encoding: CopyEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    pub(crate) fn with_limits(
        mut self,
        max_row_bytes: usize,
        max_frame_bytes: usize,
        max_fields: usize,
    ) -> Self {
        self.max_row_bytes = max_row_bytes;
        self.max_frame_bytes = max_frame_bytes;
        self.max_fields = max_fields;
        self
    }

    pub(crate) fn from_options(options: &CopyOptions, encoding: CopyEncoding) -> Self {
        Self::new(
            options.effective_delimiter(),
            options.effective_null().as_bytes().to_vec(),
        )
        .with_encoding(encoding)
    }

    #[cfg(test)]
    pub(crate) fn delimiter(&self) -> u8 {
        self.delimiter
    }

    #[cfg(test)]
    pub(crate) fn null_bytes(&self) -> &[u8] {
        &self.null_bytes
    }

    #[cfg(test)]
    pub(crate) fn encoding(&self) -> CopyEncoding {
        self.encoding
    }

    pub(crate) fn encode_row(&self, fields: &[Option<Vec<u8>>]) -> Vec<u8> {
        let estimated: usize = fields
            .iter()
            .map(|field| field.as_ref().map_or(self.null_bytes.len(), Vec::len) + 1)
            .sum();
        let mut out = Vec::with_capacity(estimated.max(1));
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(self.delimiter);
            }
            match field {
                None => out.extend_from_slice(&self.null_bytes),
                Some(bytes) => self.write_escaped(&mut out, bytes),
            }
        }
        out.push(b'\n');
        out
    }

    fn escaped_len(&self, bytes: &[u8]) -> Result<usize, CopyError> {
        let mut len = 0usize;
        for &b in bytes {
            let add = match b {
                0x08 | 0x0c | b'\n' | b'\r' | b'\t' | 0x0b | b'\\' => 2,
                c if c == self.delimiter => 2,
                _ => 1,
            };
            len = len.checked_add(add).ok_or_else(|| {
                CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                )
            })?;
            if len > self.max_row_bytes {
                return Err(CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                ));
            }
        }
        Ok(len)
    }

    pub(crate) fn encode_row_checked(
        &self,
        fields: &[Option<Vec<u8>>],
    ) -> Result<Vec<u8>, CopyError> {
        if fields.len() > self.max_fields {
            return Err(CopyError::new(
                CopyOutBudgetError::FieldsExceeded.sqlstate(),
                CopyOutBudgetError::FieldsExceeded.message(),
                None,
            ));
        }
        let mut total_len = 0usize;
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                total_len = total_len.checked_add(1).ok_or_else(|| {
                    CopyError::new(
                        CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                        CopyOutBudgetError::RowBytesExceeded.message(),
                        None,
                    )
                })?;
            }
            let field_len = match field {
                None => self.null_bytes.len(),
                Some(bytes) => {
                    match self.encoding {
                        CopyEncoding::Utf8 => {
                            if bytes.contains(&0) {
                                return Err(CopyError::new(
                                    "22021",
                                    "invalid byte sequence for encoding \"UTF8\": 0x00",
                                    None,
                                ));
                            }
                            if std::str::from_utf8(bytes).is_err() {
                                return Err(CopyError::new(
                                    "22021",
                                    format!(
                                        "invalid byte sequence for encoding \"{}\"",
                                        self.encoding.name()
                                    ),
                                    None,
                                ));
                            }
                        }
                    }
                    self.escaped_len(bytes)?
                }
            };
            total_len = total_len.checked_add(field_len).ok_or_else(|| {
                CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                )
            })?;
            if total_len > self.max_row_bytes {
                return Err(CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                ));
            }
        }
        total_len = total_len.checked_add(1).ok_or_else(|| {
            CopyError::new(
                CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                CopyOutBudgetError::RowBytesExceeded.message(),
                None,
            )
        })?;
        check_copy_out_payload_len(total_len, self.max_row_bytes, self.max_frame_bytes)?;
        let mut out = Vec::with_capacity(total_len);
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(self.delimiter);
            }
            match field {
                None => out.extend_from_slice(&self.null_bytes),
                Some(bytes) => self.write_escaped(&mut out, bytes),
            }
        }
        out.push(b'\n');
        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }

    fn write_escaped(&self, out: &mut Vec<u8>, bytes: &[u8]) {
        for &b in bytes {
            match b {
                0x08 => out.extend_from_slice(b"\\b"),
                0x0c => out.extend_from_slice(b"\\f"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x0b => out.extend_from_slice(b"\\v"),
                b'\\' => out.extend_from_slice(b"\\\\"),
                c if c == self.delimiter => {
                    out.push(b'\\');
                    out.push(c);
                }
                c => out.push(c),
            }
        }
    }
}

/// PostgreSQL 18 CSV-format COPY OUT row encoder matching PG18
/// `CopyAttributeOutCSV`:
/// - SQL `NULL` (`None`) is always emitted unquoted as `null_bytes` (even when
///   `FORCE_QUOTE` is active for that column).
/// - Non-NULL fields are quoted with `quote` when `force_quote[col]` is set,
///   when the field equals `null_bytes` (so empty strings quote as `""` under
///   default CSV `NULL ''` and literal `'NA'` quotes under `NULL 'NA'`), when
///   `fields.len() == 1` and the field equals `\.` (matching PG18's
///   `single_attr` safeguard), or when the field contains `delimiter`,
///   `quote`, `\n`, or `\r`.
/// - Inside a quoted field, occurrences of `quote` or `escape` are preceded by
///   `escape` (doubled quotes when `escape == quote`, or `escape + quote` /
///   `escape + escape` when `escape != quote`).
/// - Header lines are encoded with `force_quote = false` and are never counted
///   in `COPY n`.
/// - Each logical record (including fields containing embedded CR/LF/CRLF) is
///   terminated by `\n` in one `CopyData` (`d`) frame, with no script `\.`
///   trailer line.
pub(crate) struct CopyCsvEncoder {
    delimiter: u8,
    null_bytes: Vec<u8>,
    quote: u8,
    escape: u8,
    force_quote: Vec<bool>,
    encoding: CopyEncoding,
    max_row_bytes: usize,
    max_frame_bytes: usize,
    max_fields: usize,
}

impl CopyCsvEncoder {
    pub(crate) fn new(
        delimiter: u8,
        null_bytes: Vec<u8>,
        quote: u8,
        escape: u8,
        force_quote: Vec<bool>,
    ) -> Self {
        Self {
            delimiter,
            null_bytes,
            quote,
            escape,
            force_quote,
            encoding: CopyEncoding::Utf8,
            max_row_bytes: DEFAULT_MAX_COPY_OUT_ROW_BYTES,
            max_frame_bytes: DEFAULT_MAX_COPY_OUT_FRAME_BYTES,
            max_fields: DEFAULT_MAX_COPY_OUT_FIELDS,
        }
    }

    pub(crate) fn with_encoding(mut self, encoding: CopyEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    pub(crate) fn with_limits(
        mut self,
        max_row_bytes: usize,
        max_frame_bytes: usize,
        max_fields: usize,
    ) -> Self {
        self.max_row_bytes = max_row_bytes;
        self.max_frame_bytes = max_frame_bytes;
        self.max_fields = max_fields;
        self
    }

    pub(crate) fn from_options(
        options: &CopyOptions,
        force_quote: Vec<bool>,
        encoding: CopyEncoding,
    ) -> Self {
        Self::new(
            options.effective_delimiter(),
            options.effective_null().as_bytes().to_vec(),
            options.effective_quote(),
            options.effective_escape(),
            force_quote,
        )
        .with_encoding(encoding)
    }

    #[cfg(test)]
    pub(crate) fn delimiter(&self) -> u8 {
        self.delimiter
    }

    #[cfg(test)]
    pub(crate) fn null_bytes(&self) -> &[u8] {
        &self.null_bytes
    }

    #[cfg(test)]
    pub(crate) fn quote(&self) -> u8 {
        self.quote
    }

    #[cfg(test)]
    pub(crate) fn escape(&self) -> u8 {
        self.escape
    }

    #[cfg(test)]
    pub(crate) fn force_quote(&self) -> &[bool] {
        &self.force_quote
    }

    #[cfg(test)]
    pub(crate) fn encoding(&self) -> CopyEncoding {
        self.encoding
    }

    fn validate_bytes(&self, bytes: &[u8]) -> Result<(), CopyError> {
        match self.encoding {
            CopyEncoding::Utf8 => {
                if bytes.contains(&0) {
                    return Err(CopyError::new(
                        "22021",
                        "invalid byte sequence for encoding \"UTF8\": 0x00",
                        None,
                    ));
                }
                if std::str::from_utf8(bytes).is_err() {
                    return Err(CopyError::new(
                        "22021",
                        format!(
                            "invalid byte sequence for encoding \"{}\"",
                            self.encoding.name()
                        ),
                        None,
                    ));
                }
            }
        }
        Ok(())
    }

    fn needs_quoting(&self, bytes: &[u8], force_quote: bool, single_attr: bool) -> bool {
        if force_quote {
            return true;
        }
        if bytes == self.null_bytes.as_slice() {
            return true;
        }
        if single_attr && bytes == b"\\." {
            return true;
        }
        bytes
            .iter()
            .any(|&b| b == self.delimiter || b == self.quote || b == b'\n' || b == b'\r')
    }

    fn field_encoded_len(
        &self,
        bytes: &[u8],
        force_quote: bool,
        single_attr: bool,
    ) -> Result<usize, CopyError> {
        if !self.needs_quoting(bytes, force_quote, single_attr) {
            if bytes.len() > self.max_row_bytes {
                return Err(CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                ));
            }
            return Ok(bytes.len());
        }
        let mut len = 2usize;
        for &b in bytes {
            let add = if b == self.quote || b == self.escape {
                2
            } else {
                1
            };
            len = len.checked_add(add).ok_or_else(|| {
                CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                )
            })?;
            if len > self.max_row_bytes {
                return Err(CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                ));
            }
        }
        Ok(len)
    }

    fn write_field(&self, out: &mut Vec<u8>, bytes: &[u8], force_quote: bool, single_attr: bool) {
        if self.needs_quoting(bytes, force_quote, single_attr) {
            out.push(self.quote);
            for &b in bytes {
                if b == self.quote || b == self.escape {
                    out.push(self.escape);
                }
                out.push(b);
            }
            out.push(self.quote);
        } else {
            out.extend_from_slice(bytes);
        }
    }

    pub(crate) fn encode_header(&self, column_names: &[&str]) -> Vec<u8> {
        let estimated: usize = column_names.iter().map(|name| name.len() + 3).sum();
        let mut out = Vec::with_capacity(estimated.max(1));
        let single_attr = column_names.len() == 1;
        for (idx, name) in column_names.iter().enumerate() {
            if idx > 0 {
                out.push(self.delimiter);
            }
            self.write_field(&mut out, name.as_bytes(), false, single_attr);
        }
        out.push(b'\n');
        out
    }

    pub(crate) fn encode_header_checked(
        &self,
        column_names: &[&str],
    ) -> Result<Vec<u8>, CopyError> {
        if column_names.len() > self.max_fields {
            return Err(CopyError::new(
                CopyOutBudgetError::FieldsExceeded.sqlstate(),
                CopyOutBudgetError::FieldsExceeded.message(),
                None,
            ));
        }
        let single_attr = column_names.len() == 1;
        let mut total_len = 0usize;
        for (idx, name) in column_names.iter().enumerate() {
            self.validate_bytes(name.as_bytes())?;
            if idx > 0 {
                total_len = total_len.checked_add(1).ok_or_else(|| {
                    CopyError::new(
                        CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                        CopyOutBudgetError::RowBytesExceeded.message(),
                        None,
                    )
                })?;
            }
            let field_len = self.field_encoded_len(name.as_bytes(), false, single_attr)?;
            total_len = total_len.checked_add(field_len).ok_or_else(|| {
                CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                )
            })?;
            if total_len > self.max_row_bytes {
                return Err(CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                ));
            }
        }
        total_len = total_len.checked_add(1).ok_or_else(|| {
            CopyError::new(
                CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                CopyOutBudgetError::RowBytesExceeded.message(),
                None,
            )
        })?;
        check_copy_out_payload_len(total_len, self.max_row_bytes, self.max_frame_bytes)?;
        let mut out = Vec::with_capacity(total_len);
        for (idx, name) in column_names.iter().enumerate() {
            if idx > 0 {
                out.push(self.delimiter);
            }
            self.write_field(&mut out, name.as_bytes(), false, single_attr);
        }
        out.push(b'\n');
        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }

    pub(crate) fn encode_row(&self, fields: &[Option<Vec<u8>>]) -> Vec<u8> {
        let estimated: usize = fields
            .iter()
            .map(|field| field.as_ref().map_or(self.null_bytes.len(), Vec::len) + 3)
            .sum();
        let mut out = Vec::with_capacity(estimated.max(1));
        let single_attr = fields.len() == 1;
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(self.delimiter);
            }
            match field {
                // SQL NULL is never quoted, even when FORCE_QUOTE is active.
                None => out.extend_from_slice(&self.null_bytes),
                Some(bytes) => {
                    let force = self.force_quote.get(idx).copied().unwrap_or(false);
                    self.write_field(&mut out, bytes, force, single_attr);
                }
            }
        }
        out.push(b'\n');
        out
    }

    pub(crate) fn encode_row_checked(
        &self,
        fields: &[Option<Vec<u8>>],
    ) -> Result<Vec<u8>, CopyError> {
        if fields.len() > self.max_fields {
            return Err(CopyError::new(
                CopyOutBudgetError::FieldsExceeded.sqlstate(),
                CopyOutBudgetError::FieldsExceeded.message(),
                None,
            ));
        }
        let single_attr = fields.len() == 1;
        let mut total_len = 0usize;
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                total_len = total_len.checked_add(1).ok_or_else(|| {
                    CopyError::new(
                        CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                        CopyOutBudgetError::RowBytesExceeded.message(),
                        None,
                    )
                })?;
            }
            let field_len = match field {
                None => self.null_bytes.len(),
                Some(bytes) => {
                    self.validate_bytes(bytes)?;
                    let force = self.force_quote.get(idx).copied().unwrap_or(false);
                    self.field_encoded_len(bytes, force, single_attr)?
                }
            };
            total_len = total_len.checked_add(field_len).ok_or_else(|| {
                CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                )
            })?;
            if total_len > self.max_row_bytes {
                return Err(CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                ));
            }
        }
        total_len = total_len.checked_add(1).ok_or_else(|| {
            CopyError::new(
                CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                CopyOutBudgetError::RowBytesExceeded.message(),
                None,
            )
        })?;
        check_copy_out_payload_len(total_len, self.max_row_bytes, self.max_frame_bytes)?;
        let mut out = Vec::with_capacity(total_len);
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(self.delimiter);
            }
            match field {
                None => out.extend_from_slice(&self.null_bytes),
                Some(bytes) => {
                    let force = self.force_quote.get(idx).copied().unwrap_or(false);
                    self.write_field(&mut out, bytes, force, single_attr);
                }
            }
        }
        out.push(b'\n');
        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }
}

/// Resolve `FORCE_QUOTE *` or `FORCE_QUOTE (col, ...)` against actual output
/// columns before emitting `CopyOutResponse` (`H`).
pub(crate) fn resolve_force_quote_flags(
    options: &CopyOptions,
    columns: &[crate::conn::ColumnInfo],
    relation_name: Option<&str>,
) -> Result<Vec<bool>, CopyError> {
    let Some(entry) = &options.force_quote else {
        return Ok(vec![false; columns.len()]);
    };
    match &entry.value {
        CopyColumnSelection::All(_) => Ok(vec![true; columns.len()]),
        CopyColumnSelection::Columns {
            columns: requested, ..
        } => {
            let mut flags = vec![false; columns.len()];
            let mut seen = HashSet::with_capacity(requested.len());
            for ident in requested {
                if !seen.insert(ident.value.as_str()) {
                    return Err(CopyError::new(
                        "42701",
                        format!("column \"{}\" specified more than once", ident.value),
                        Some(ident.span),
                    ));
                }
                let Some(idx) = columns.iter().position(|col| col.name == ident.value) else {
                    let message = match relation_name {
                        Some(rel) => format!(
                            "column \"{}\" of relation \"{rel}\" does not exist",
                            ident.value
                        ),
                        None => format!("column \"{}\" does not exist", ident.value),
                    };
                    return Err(CopyError::new("42703", message, Some(ident.span)));
                };
                flags[idx] = true;
            }
            Ok(flags)
        }
    }
}

/// PostgreSQL 18 binary-format COPY OUT encoder matching PG18
/// `copyto.c::CopyToBinaryStart`, `CopyToBinaryOneRow`, and `CopyToBinaryEnd`:
/// - Buffers the 19-byte fixed header (`PGCOPY\n\377\r\n\0` + `Int32` flags=0 +
///   `Int32` extension length=0) and prepends it to the first row's `CopyData`
///   (`d`) frame (matching PG18's `fe_msgbuf` buffering).
/// - Encodes each tuple as big-endian `Int16` column count followed by each
///   field's `Int32(-1)` for SQL NULL or `Int32(len)` + raw binary payload
///   bytes (`Int32(0)` with 0 bytes for empty non-NULL values).
/// - Emits the explicit big-endian `Int16(-1)` (`0xFFFF`) file trailer in its
///   own `CopyData` (`d`) frame after the last row — or combined with the
///   buffered 19-byte header in a single 21-byte `d` frame when 0 rows were
///   exported — immediately before `CopyDone` (`c`).
pub(crate) struct CopyBinaryEncoder {
    column_count: i16,
    header_pending: bool,
    max_row_bytes: usize,
    max_frame_bytes: usize,
    max_fields: usize,
}

impl CopyBinaryEncoder {
    pub(crate) fn new(column_count: usize) -> Result<Self, CopyError> {
        let count = i16::try_from(column_count).map_err(|_| {
            CopyError::new(
                "54000",
                "COPY column count exceeds PostgreSQL protocol limit",
                None,
            )
        })?;
        Ok(Self {
            column_count: count,
            header_pending: true,
            max_row_bytes: DEFAULT_MAX_COPY_OUT_ROW_BYTES,
            max_frame_bytes: DEFAULT_MAX_COPY_OUT_FRAME_BYTES,
            max_fields: DEFAULT_MAX_COPY_OUT_FIELDS,
        })
    }

    pub(crate) fn with_limits(
        mut self,
        max_row_bytes: usize,
        max_frame_bytes: usize,
        max_fields: usize,
    ) -> Self {
        self.max_row_bytes = max_row_bytes;
        self.max_frame_bytes = max_frame_bytes;
        self.max_fields = max_fields;
        self
    }

    pub(crate) fn write_header(out: &mut Vec<u8>) {
        out.extend_from_slice(&COPY_BINARY_SIGNATURE);
        out.extend_from_slice(&0i32.to_be_bytes());
        out.extend_from_slice(&0i32.to_be_bytes());
    }

    pub(crate) fn encode_row(&mut self, fields: &[Option<Vec<u8>>]) -> Result<Vec<u8>, CopyError> {
        if fields.len() > self.max_fields {
            return Err(CopyError::new(
                CopyOutBudgetError::FieldsExceeded.sqlstate(),
                CopyOutBudgetError::FieldsExceeded.message(),
                None,
            ));
        }
        if fields.len() != self.column_count as usize {
            return Err(CopyError::new(
                "XX000",
                "COPY TO binary row column count mismatch",
                None,
            ));
        }
        let mut payload_bytes = 2usize;
        for field in fields {
            payload_bytes = payload_bytes.checked_add(4).ok_or_else(|| {
                CopyError::new(
                    CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                    CopyOutBudgetError::RowBytesExceeded.message(),
                    None,
                )
            })?;
            if let Some(bytes) = field {
                i32::try_from(bytes.len()).map_err(|_| {
                    CopyError::new(
                        "54000",
                        "COPY binary field exceeds PostgreSQL maximum length",
                        None,
                    )
                })?;
                payload_bytes = payload_bytes.checked_add(bytes.len()).ok_or_else(|| {
                    CopyError::new(
                        CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                        CopyOutBudgetError::RowBytesExceeded.message(),
                        None,
                    )
                })?;
            }
        }
        let header_len = if self.header_pending {
            COPY_BINARY_FIXED_HEADER_LEN
        } else {
            0
        };
        let total_len = header_len.checked_add(payload_bytes).ok_or_else(|| {
            CopyError::new(
                CopyOutBudgetError::RowBytesExceeded.sqlstate(),
                CopyOutBudgetError::RowBytesExceeded.message(),
                None,
            )
        })?;
        check_copy_out_payload_len(total_len, self.max_row_bytes, self.max_frame_bytes)?;
        let mut out = Vec::with_capacity(total_len);
        if self.header_pending {
            Self::write_header(&mut out);
            self.header_pending = false;
        }
        out.extend_from_slice(&self.column_count.to_be_bytes());
        for field in fields {
            match field {
                None => out.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    out.extend_from_slice(bytes);
                }
            }
        }
        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }

    pub(crate) fn finish_trailer(&mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(if self.header_pending {
            COPY_BINARY_FIXED_HEADER_LEN + 2
        } else {
            2
        });
        if self.header_pending {
            Self::write_header(&mut out);
            self.header_pending = false;
        }
        out.extend_from_slice(&(-1i16).to_be_bytes());
        out
    }

    pub(crate) fn finish_trailer_checked(&mut self) -> Result<Vec<u8>, CopyError> {
        let total_len = if self.header_pending {
            COPY_BINARY_FIXED_HEADER_LEN + 2
        } else {
            2
        };
        check_copy_out_payload_len(total_len, self.max_row_bytes, self.max_frame_bytes)?;
        Ok(self.finish_trailer())
    }
}

enum CopyOutEncoder {
    Text(CopyTextEncoder),
    Csv(CopyCsvEncoder),
    Binary(CopyBinaryEncoder),
}

impl CopyOutEncoder {
    fn is_binary(&self) -> bool {
        matches!(self, Self::Binary(_))
    }

    fn from_options(
        options: &CopyOptions,
        columns: &[crate::conn::ColumnInfo],
        relation_name: Option<&str>,
        encoding: CopyEncoding,
        budget: CopyOutBudget,
    ) -> Result<(Self, Option<Vec<u8>>), CopyError> {
        match options.effective_format() {
            CopyFormat::Text => Ok((
                Self::Text(CopyTextEncoder::from_options(options, encoding).with_limits(
                    budget.max_row_bytes,
                    budget.max_frame_bytes,
                    budget.max_fields,
                )),
                None,
            )),
            CopyFormat::Csv => {
                let force_quote = resolve_force_quote_flags(options, columns, relation_name)?;
                let encoder = CopyCsvEncoder::from_options(options, force_quote, encoding)
                    .with_limits(
                        budget.max_row_bytes,
                        budget.max_frame_bytes,
                        budget.max_fields,
                    );
                let header = if options.effective_header() == CopyHeader::On {
                    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
                    Some(encoder.encode_header_checked(&names)?)
                } else {
                    None
                };
                Ok((Self::Csv(encoder), header))
            }
            CopyFormat::Binary => Ok((
                Self::Binary(CopyBinaryEncoder::new(columns.len())?.with_limits(
                    budget.max_row_bytes,
                    budget.max_frame_bytes,
                    budget.max_fields,
                )),
                None,
            )),
        }
    }

    fn encode_row_checked(&mut self, fields: &[Option<Vec<u8>>]) -> Result<Vec<u8>, CopyError> {
        match self {
            Self::Text(enc) => enc.encode_row_checked(fields),
            Self::Csv(enc) => enc.encode_row_checked(fields),
            Self::Binary(enc) => enc.encode_row(fields),
        }
    }

    fn finish_trailer_checked(&mut self) -> Result<Option<Vec<u8>>, CopyError> {
        match self {
            Self::Text(_) | Self::Csv(_) => Ok(None),
            Self::Binary(enc) => enc.finish_trailer_checked().map(Some),
        }
    }
}

struct CopyOutCloseGuard<'a> {
    context: &'a dyn TiDBContext,
    active: bool,
}

impl<'a> CopyOutCloseGuard<'a> {
    fn new(context: &'a dyn TiDBContext) -> Self {
        #[cfg(test)]
        COPY_OUT_TABLE_OPEN_GUARDS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self {
            context,
            active: true,
        }
    }

    fn close(&mut self) {
        if self.active {
            self.active = false;
            #[cfg(test)]
            COPY_OUT_TABLE_OPEN_GUARDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            let _ = self.context.pg_copy_out_close();
        }
    }
}

impl Drop for CopyOutCloseGuard<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

struct CopyOutSocket<'a> {
    socket: &'a mut PgTransport,
    previous_write_timeout: Option<Duration>,
    write_budget: Option<Duration>,
    total_deadline: Option<Instant>,
    short_timeout_active: bool,
}

impl<'a> CopyOutSocket<'a> {
    fn enter(
        socket: &'a mut PgTransport,
        write_stall_duration: Option<Duration>,
        total_deadline: Option<Instant>,
    ) -> io::Result<Self> {
        let previous_write_timeout = socket.write_timeout().ok().flatten();
        #[cfg(test)]
        let write_budget = copy_out_write_budget_override_for_test()
            .or(write_stall_duration)
            .or(previous_write_timeout)
            .filter(|timeout| !timeout.is_zero());
        #[cfg(not(test))]
        let write_budget = write_stall_duration
            .or(previous_write_timeout)
            .filter(|timeout| !timeout.is_zero());
        let mut poll_timeout = write_budget
            .map(|timeout| timeout.min(COPY_OUT_CANCEL_POLL_INTERVAL))
            .unwrap_or(COPY_OUT_CANCEL_POLL_INTERVAL);
        if let Some(deadline) = total_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                poll_timeout = poll_timeout.min(remaining);
            }
        }
        poll_timeout = poll_timeout.max(Duration::from_millis(1));
        if let Err(err) = socket.set_write_timeout(Some(poll_timeout)) {
            socket.mark_framing_broken();
            return Err(err);
        }
        Ok(Self {
            socket,
            previous_write_timeout,
            write_budget,
            total_deadline,
            short_timeout_active: true,
        })
    }

    fn total_deadline_exceeded(&self) -> bool {
        self.total_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn effective_frame_write_budget(&self) -> Option<Duration> {
        let remaining_total = self
            .total_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        match (self.write_budget, remaining_total) {
            (Some(stall), Some(rem)) => Some(stall.min(rem)),
            (Some(stall), None) => Some(stall),
            (None, Some(rem)) => Some(rem),
            (None, None) => None,
        }
    }

    fn mark_framing_broken(&mut self) {
        self.socket.mark_framing_broken();
    }

    fn restore_write_timeout(&mut self) {
        if self.short_timeout_active {
            self.short_timeout_active = false;
            let _ = self.socket.set_write_timeout(self.previous_write_timeout);
        }
    }

    fn write_cancellable(
        &mut self,
        tag: u8,
        body: &[u8],
        cancel: &CancellationToken,
        shutdown: Option<&AtomicBool>,
        admission: Option<&CopyOutAdmissionGuard>,
    ) -> io::Result<CancellableWriteOutcome> {
        let frame_budget = self.effective_frame_write_budget();
        let mut frame_write_guard = admission.map(CopyOutAdmissionGuard::begin_frame_write);
        let result = write_message_cancellable(
            self.socket,
            tag,
            body,
            cancel,
            shutdown,
            frame_budget,
            |written| {
                if let Some(guard) = admission {
                    guard.record_backpressure_event();
                }
                if let Some(write_guard) = frame_write_guard.as_mut() {
                    write_guard.mark_progress(written > 0);
                }
            },
        );
        drop(frame_write_guard);
        if result.is_err() {
            self.socket.mark_framing_broken();
        }
        result
    }

    fn write_encoded_error(
        &mut self,
        encoded: &[u8],
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<CopyExecutionOutcome> {
        if is_copy_out_shutdown(shutdown) || !self.socket.is_peer_alive() {
            self.socket.mark_framing_broken();
            self.restore_write_timeout();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        debug_assert!(encoded.len() >= 5 && encoded[0] == b'E');
        let never_cancel = CancellationToken::new();
        let result = write_message_cancellable(
            self.socket,
            b'E',
            &encoded[5..],
            &never_cancel,
            shutdown,
            self.write_budget,
            |_written| {},
        );
        self.restore_write_timeout();
        match result {
            Ok(CancellableWriteOutcome::Written) => Ok(CopyExecutionOutcome::Failed {
                discard_tail: false,
            }),
            Ok(
                CancellableWriteOutcome::Shutdown
                | CancellableWriteOutcome::CancelledClean
                | CancellableWriteOutcome::CancelledPartial,
            ) => {
                self.socket.mark_framing_broken();
                Ok(CopyExecutionOutcome::Terminate)
            }
            Err(err) => {
                self.socket.mark_framing_broken();
                Err(err)
            }
        }
    }

    fn write_error_outcome(
        &mut self,
        state: &str,
        message: &str,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<CopyExecutionOutcome> {
        let mut encoded = Vec::new();
        write_copy_out_error(&mut encoded, state, message)?;
        self.write_encoded_error(&encoded, shutdown)
    }

    fn write_cancel_error_outcome(
        &mut self,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<CopyExecutionOutcome> {
        if is_copy_out_shutdown(shutdown) || !self.socket.is_peer_alive() {
            self.socket.mark_framing_broken();
            self.restore_write_timeout();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        let mut encoded = Vec::new();
        write_error(
            &mut encoded,
            "ERROR",
            "57014",
            "canceling statement due to user request",
        )?;
        self.write_encoded_error(&encoded, shutdown)
    }

    fn write_query_conn_error_outcome(
        &mut self,
        error: &ConnError,
        query_sql: &str,
        outer_prefix_chars: usize,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<CopyExecutionOutcome> {
        let mut encoded = Vec::new();
        write_copy_query_conn_error(&mut encoded, error, query_sql, outer_prefix_chars)?;
        self.write_encoded_error(&encoded, shutdown)
    }

    fn write_complete(
        &mut self,
        copied_rows: u64,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<CopyExecutionOutcome> {
        if is_copy_out_shutdown(shutdown) || !self.socket.is_peer_alive() {
            self.socket.mark_framing_broken();
            self.restore_write_timeout();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        let complete = format!("COPY {copied_rows}\0");
        let never_cancel = CancellationToken::new();
        let result = write_message_cancellable(
            self.socket,
            b'C',
            complete.as_bytes(),
            &never_cancel,
            shutdown,
            self.write_budget,
            |_written| {},
        );
        self.restore_write_timeout();
        match result {
            Ok(CancellableWriteOutcome::Written) => {
                Ok(CopyExecutionOutcome::Completed { copied_rows })
            }
            Ok(
                CancellableWriteOutcome::Shutdown
                | CancellableWriteOutcome::CancelledClean
                | CancellableWriteOutcome::CancelledPartial,
            ) => {
                self.socket.mark_framing_broken();
                Ok(CopyExecutionOutcome::Terminate)
            }
            Err(err) => {
                self.socket.mark_framing_broken();
                Err(err)
            }
        }
    }
}

impl Drop for CopyOutSocket<'_> {
    fn drop(&mut self) {
        self.restore_write_timeout();
    }
}

fn write_copy_out_pre_h_encoded_error(
    socket: &mut PgTransport,
    encoded: &[u8],
    shutdown: Option<&AtomicBool>,
) -> io::Result<CopyExecutionOutcome> {
    if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    let mut stream = match CopyOutSocket::enter(socket, None, None) {
        Ok(stream) => stream,
        Err(err) => {
            if is_copy_out_shutdown(shutdown) {
                return Ok(CopyExecutionOutcome::Terminate);
            }
            return Err(err);
        }
    };
    stream.write_encoded_error(encoded, shutdown)
}

fn write_copy_out_pre_h_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    shutdown: Option<&AtomicBool>,
) -> io::Result<CopyExecutionOutcome> {
    let mut encoded = Vec::new();
    write_copy_out_error(&mut encoded, state, message)?;
    write_copy_out_pre_h_encoded_error(socket, &encoded, shutdown)
}

fn write_copy_out_pre_h_error_position(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    position: Option<usize>,
    shutdown: Option<&AtomicBool>,
) -> io::Result<CopyExecutionOutcome> {
    let mut encoded = Vec::new();
    write_error_position(&mut encoded, "ERROR", state, message, position)?;
    write_copy_out_pre_h_encoded_error(socket, &encoded, shutdown)
}

fn write_copy_out_pre_h_function_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    position: Option<usize>,
    hint: Option<&str>,
    detail: Option<&str>,
    shutdown: Option<&AtomicBool>,
) -> io::Result<CopyExecutionOutcome> {
    let mut encoded = Vec::new();
    write_function_error_with_severity(&mut encoded, "ERROR", state, message, position, hint, detail)?;
    write_copy_out_pre_h_encoded_error(socket, &encoded, shutdown)
}

fn write_copy_out_pre_h_query_conn_error(
    socket: &mut PgTransport,
    error: &ConnError,
    query_sql: &str,
    outer_prefix_chars: usize,
    shutdown: Option<&AtomicBool>,
) -> io::Result<CopyExecutionOutcome> {
    let mut encoded = Vec::new();
    write_copy_query_conn_error(&mut encoded, error, query_sql, outer_prefix_chars)?;
    write_copy_out_pre_h_encoded_error(socket, &encoded, shutdown)
}

fn write_copy_out_pre_h_cancel_error(
    socket: &mut PgTransport,
    shutdown: Option<&AtomicBool>,
) -> io::Result<CopyExecutionOutcome> {
    let mut encoded = Vec::new();
    write_error(
        &mut encoded,
        "ERROR",
        "57014",
        "canceling statement due to user request",
    )?;
    write_copy_out_pre_h_encoded_error(socket, &encoded, shutdown)
}

enum CopyOutRowWriteOutcome {
    Written,
    EncodeError(&'static str, String),
    BudgetError(CopyOutBudgetError),
    CancelledClean,
    CancelledPartial,
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
fn encode_and_write_copy_out_row(
    stream: &mut CopyOutSocket<'_>,
    row: Vec<crate::conn::Value>,
    remaining_batch_bytes: usize,
    column_oids: &[u32],
    native_types: &[crate::conn::NativeType],
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
    encoder: &mut CopyOutEncoder,
    encoded_fields: &mut Vec<Option<Vec<u8>>>,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    admission: &mut CopyOutAdmissionGuard,
    #[cfg(test)] table_name: Option<&str>,
    #[cfg(test)] copied_rows: u64,
) -> io::Result<CopyOutRowWriteOutcome> {
    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
        stream.mark_framing_broken();
        return Ok(CopyOutRowWriteOutcome::Shutdown);
    }
    if cancel.is_cancelled() {
        return Ok(CopyOutRowWriteOutcome::CancelledClean);
    }
    if stream.total_deadline_exceeded() {
        admission.record_rejection();
        return Ok(CopyOutRowWriteOutcome::BudgetError(
            CopyOutBudgetError::TotalDurationExceeded,
        ));
    }
    if row.len() != column_oids.len() {
        return Ok(CopyOutRowWriteOutcome::EncodeError(
            "XX000",
            "COPY TO row column count mismatch".to_owned(),
        ));
    }
    encoded_fields.clear();
    let is_binary = encoder.is_binary();
    for ((value, &oid), native) in row.iter().zip(column_oids).zip(native_types) {
        let encoded = if is_binary {
            crate::pg_result::encode_copy_binary_cell(value, oid, native)
        } else {
            crate::pg_result::encode_copy_text_cell(value, oid, native, interval_style)
        };
        match encoded {
            Ok(cell) => encoded_fields.push(cell),
            Err(error) => {
                encoded_fields.clear();
                return Ok(CopyOutRowWriteOutcome::EncodeError(
                    crate::pg_result::encoding_sqlstate(&error),
                    error.to_string(),
                ));
            }
        }
    }
    // Release raw row values before allocating/holding the encoded wire frame
    // so slow-reader backpressure only retains remaining batch rows + one frame.
    drop(row);
    let payload = match encoder.encode_row_checked(encoded_fields) {
        Ok(payload) => payload,
        Err(error) => {
            encoded_fields.clear();
            if error.state == "54000" {
                admission.record_rejection();
            }
            return Ok(CopyOutRowWriteOutcome::EncodeError(
                error.state,
                error.message,
            ));
        }
    };
    encoded_fields.clear();
    let frame_bytes = payload.len().saturating_add(5);
    if let Err(budget_err) = admission.update_buffered_bytes(remaining_batch_bytes, frame_bytes) {
        return Ok(CopyOutRowWriteOutcome::BudgetError(budget_err));
    }
    #[cfg(test)]
    maybe_pause_copy_out_barrier(
        stream.socket,
        table_name,
        CopyOutBarrierPoint::DuringRowEncode {
            after_rows: copied_rows,
        },
        copied_rows,
        cancel,
        shutdown,
    )?;
    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
        drop(payload);
        admission.clear_in_flight_bytes();
        stream.mark_framing_broken();
        return Ok(CopyOutRowWriteOutcome::Shutdown);
    }
    if cancel.is_cancelled() {
        drop(payload);
        admission.clear_in_flight_bytes();
        return Ok(CopyOutRowWriteOutcome::CancelledClean);
    }
    if stream.total_deadline_exceeded() {
        drop(payload);
        admission.clear_in_flight_bytes();
        admission.record_rejection();
        return Ok(CopyOutRowWriteOutcome::BudgetError(
            CopyOutBudgetError::TotalDurationExceeded,
        ));
    }
    if let Err(budget_err) = admission.reserve_output_bytes(payload.len(), 1) {
        admission.clear_in_flight_bytes();
        return Ok(CopyOutRowWriteOutcome::BudgetError(budget_err));
    }
    let write_res = stream.write_cancellable(b'd', &payload, cancel, shutdown, Some(&*admission))?;
    drop(payload);
    admission.clear_in_flight_bytes();
    match write_res {
        CancellableWriteOutcome::Written => Ok(CopyOutRowWriteOutcome::Written),
        CancellableWriteOutcome::CancelledClean => Ok(CopyOutRowWriteOutcome::CancelledClean),
        CancellableWriteOutcome::CancelledPartial => Ok(CopyOutRowWriteOutcome::CancelledPartial),
        CancellableWriteOutcome::Shutdown => Ok(CopyOutRowWriteOutcome::Shutdown),
    }
}

struct CopyOutResultGuard {
    result_set: Option<Arc<dyn ProtocolResultSet>>,
    response_lifecycle: Option<Arc<ResponseLifecycle>>,
    #[cfg(test)]
    tracked: bool,
}

impl CopyOutResultGuard {
    fn new(result: &mut QueryResult) -> Self {
        let result_set = result.result_set.take();
        let response_lifecycle = result.response_lifecycle.take();
        #[cfg(test)]
        let tracked = result_set.is_some() || response_lifecycle.is_some();
        #[cfg(test)]
        if tracked {
            COPY_OUT_QUERY_OPEN_GUARDS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        Self {
            result_set,
            response_lifecycle,
            #[cfg(test)]
            tracked,
        }
    }

    #[cfg(test)]
    fn release_tracked(&mut self) {
        if self.tracked {
            self.tracked = false;
            COPY_OUT_QUERY_OPEN_GUARDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    fn finish_and_close(&mut self) -> ConnResult<()> {
        let mut first_err = None;
        if let Some(source) = self.result_set.take() {
            if let Err(err) = source.finish() {
                first_err = Some(err);
            }
            if let Err(err) = source.close()
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        if let Some(lifecycle) = self.response_lifecycle.take() {
            lifecycle.finish();
        }
        #[cfg(test)]
        self.release_tracked();
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn close(&mut self) {
        if let Some(source) = self.result_set.take() {
            let _ = source.close();
        }
        if let Some(lifecycle) = self.response_lifecycle.take() {
            lifecycle.finish();
        }
        #[cfg(test)]
        self.release_tracked();
    }
}

impl Drop for CopyOutResultGuard {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct PreparedCopyOutQuery {
    pub(crate) result: QueryResult,
    pub(crate) column_oids: Vec<u32>,
    pub(crate) interval_style: astersql_types::pg_temporal::PgIntervalStyle,
    pub(crate) encoding: CopyEncoding,
    pub(crate) notices: Vec<(u8, Vec<u8>)>,
    guard: CopyOutResultGuard,
}

pub(crate) enum CopyOutQueryError {
    Copy(CopyError),
    Parse {
        state: &'static str,
        message: String,
        position: Option<usize>,
        hint: Option<&'static str>,
        detail: Option<&'static str>,
    },
    Conn(ConnError),
    Encoding(io::Error),
}

fn write_copy_query_conn_error<S: Write>(
    socket: &mut S,
    error: &ConnError,
    query_sql: &str,
    outer_prefix_chars: usize,
) -> io::Result<()> {
    if sqlstate(error) == "57014" {
        return write_error(
            socket,
            "ERROR",
            "57014",
            "canceling statement due to user request",
        );
    }
    let map_offset = |offset: Option<usize>| {
        offset.and_then(|off| {
            query_sql
                .get(..off)
                .map(|prefix| outer_prefix_chars + prefix.chars().count() + 1)
        })
    };
    let raw_message = error.to_string();
    let safe_message = sanitize_copy_out_error_message(&raw_message);
    if let Some(hint) = temporal_error_hint(error) {
        write_function_error_with_severity(
            socket,
            "ERROR",
            sqlstate(error),
            safe_message.as_ref(),
            None,
            Some(hint),
            None,
        )
    } else if let Some(detail) = temporal_error_detail(error) {
        write_function_error_with_severity(
            socket,
            "ERROR",
            sqlstate(error),
            safe_message.as_ref(),
            None,
            None,
            Some(detail),
        )
    } else if let ConnError::PgFunction(function) = error {
        let safe_fn = sanitize_copy_out_error_message(&function.message);
        write_function_error_with_severity(
            socket,
            "ERROR",
            function.state,
            safe_fn.as_ref(),
            map_offset(function.position),
            function.hint,
            function.detail,
        )
    } else if let ConnError::PgArray(array) = error {
        write_function_error_with_severity(
            socket,
            "ERROR",
            array.state,
            safe_message.as_ref(),
            map_offset(array.position),
            None,
            None,
        )
    } else {
        write_copy_out_error(socket, sqlstate(error), &raw_message)
    }
}

/// Adapt and execute a read-only `COPY (SELECT ... | VALUES ...) TO STDOUT`
/// query through the shared session pipeline and validate PG column OIDs and
/// type metadata before emitting `CopyOutResponse` (`H`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_copy_out_query(
    sql: &str,
    stmt: &CopyStatement,
    query_sql: &str,
    query_span: SourceSpan,
    kind: CopyQueryKind,
    context: &dyn TiDBContext,
    session: &mut PgSession,
    cancel: &CancellationToken,
    startup_epoch_micros: u128,
) -> Result<PreparedCopyOutQuery, CopyOutQueryError> {
    if kind != CopyQueryKind::Select {
        return Err(CopyOutQueryError::Copy(CopyError::new(
            "0A000",
            "COPY with DML/RETURNING query is not supported",
            Some(query_span),
        )));
    }
    session
        .effective_explicit_path(context)
        .map_err(CopyOutQueryError::Conn)?;
    let encoding = stmt
        .options
        .effective_encoding(session.client_encoding())
        .map_err(CopyOutQueryError::Copy)?;

    session.relation_error_position = None;
    session.function_error_hint = None;
    session.error_detail = None;

    let outer_prefix_chars = sql
        .get(..query_span.start)
        .map_or(0, |prefix| prefix.chars().count());
    let map_pos = |inner_pos: Option<usize>| inner_pos.map(|p| outer_prefix_chars + p);

    let mut notices = Vec::new();
    let mut result = match SessionQuery::parse(query_sql) {
        Ok(Some(
            query @ (SessionQuery::CurrentSetting { .. }
            | SessionQuery::Sequence(
                astersql_session::runtime::PgSequenceCommand::Value { next: false, .. },
                Some(_),
            )),
        )) => session
            .execute(&query, context)
            .map_err(CopyOutQueryError::Conn)?,
        Ok(Some(_)) => {
            return Err(CopyOutQueryError::Copy(CopyError::new(
                "0A000",
                "COPY query must be a read-only SELECT statement",
                Some(query_span),
            )));
        }
        Err((state, message)) => {
            return Err(CopyOutQueryError::Parse {
                state,
                message,
                position: query_span.pg_position(sql),
                hint: None,
                detail: None,
            });
        }
        Ok(None) => {
            let temporal_diagnostics =
                crate::pg_result::time_precision_diagnostics(query_sql).map_err(|(state, msg)| {
                    CopyOutQueryError::Parse {
                        state,
                        message: msg,
                        position: query_span.pg_position(sql),
                        hint: None,
                        detail: None,
                    }
                })?;
            notices.extend(temporal_diagnostics);

            let catalog = crate::pg_catalog::CatalogQuery::parse_session(query_sql, context, session)
                .map_err(|(state, message)| CopyOutQueryError::Parse {
                    state,
                    message,
                    position: query_span.pg_position(sql),
                    hint: None,
                    detail: None,
                })?;
            if let Some(catalog) = catalog {
                catalog
                    .execute(context, cancel)
                    .map_err(CopyOutQueryError::Conn)?
            } else {
                let adapted = crate::pg_name::adapt(query_sql, context, session)
                    .and_then(|adapted| {
                        crate::pg_sql::adapt_with_session(&adapted, context, session)
                    })
                    .and_then(|adapted| {
                        crate::pg_result::adapt_session_query(&adapted, startup_epoch_micros)
                            .map(|s| s.into_owned())
                    })
                    .and_then(|adapted| {
                        crate::pg_result::command(&adapted).and_then(|command| match command {
                            Some("SELECT") => Ok(adapted),
                            _ => Err(("42601", "COPY query must be a SELECT statement".into())),
                        })
                    })
                    .map_err(|(state, message)| CopyOutQueryError::Parse {
                        state,
                        message,
                        position: map_pos(session.relation_error_position)
                            .or_else(|| query_span.pg_position(sql)),
                        hint: session.function_error_hint,
                        detail: session.error_detail,
                    })?;

                if cancel.is_cancelled() {
                    return Err(CopyOutQueryError::Copy(CopyError::new(
                        "57014",
                        "canceling statement due to user request",
                        None,
                    )));
                }

                let mut results = context
                    .execute_query_streaming(&adapted, false, cancel)
                    .map_err(CopyOutQueryError::Conn)?;
                if results.len() != 1 {
                    for mut r in results {
                        if let Some(rs) = r.result_set.take() {
                            let _ = rs.close();
                        }
                        if let Some(lc) = r.response_lifecycle.take() {
                            lc.finish();
                        }
                    }
                    return Err(CopyOutQueryError::Copy(CopyError::new(
                        "0A000",
                        "unsupported result multiplicity",
                        Some(query_span),
                    )));
                }
                results.pop().unwrap()
            }
        }
    };

    let guard = CopyOutResultGuard::new(&mut result);

    let column_oids =
        crate::pg_result::copy_out_column_oids(&result.columns, &result.native_types)
            .map_err(CopyOutQueryError::Encoding)?;
    let is_binary = stmt.options.effective_format() == CopyFormat::Binary;
    if is_binary {
        crate::pg_result::validate_copy_binary_columns(&column_oids, &result.native_types)
            .map_err(CopyOutQueryError::Encoding)?;
    }
    let interval_style = if is_binary {
        Default::default()
    } else {
        crate::pg_result::interval_style_for_native_types(&result.native_types, context)
            .map_err(CopyOutQueryError::Conn)?
    };

    Ok(PreparedCopyOutQuery {
        result,
        column_oids,
        interval_style,
        encoding,
        notices,
        guard,
    })
}

/// Execute an opened `COPY <table> [(col, ...)] TO STDOUT` or
/// `COPY (<SELECT | VALUES>) TO STDOUT` (text, CSV, or binary format) over the
/// shared session with bounded admission, memory/frame/output budgets, and
/// slow-reader backpressure enforcement.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_copy_out(
    socket: &mut PgTransport,
    sql: &str,
    stmt: &CopyStatement,
    context: &dyn TiDBContext,
    session: &mut PgSession,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    startup_epoch_micros: u128,
    tracker: &Arc<CopyOutResourceTracker>,
) -> io::Result<CopyExecutionOutcome> {
    if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        return write_copy_out_pre_h_cancel_error(socket, shutdown);
    }
    let budget = tracker.budget();
    let mut admission = match tracker.try_admit(budget) {
        Ok(admission) => admission,
        Err(budget_err) => {
            return write_copy_out_pre_h_error(
                socket,
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
    };
    let result = match &stmt.source {
        CopySource::Table { relation, columns } => execute_copy_out_table(
            socket,
            sql,
            stmt,
            relation,
            columns.as_ref(),
            context,
            session,
            cancel,
            shutdown,
            &mut admission,
        ),
        CopySource::Query {
            sql: query_sql,
            query_span,
            kind,
            ..
        } => execute_copy_out_query(
            socket,
            sql,
            stmt,
            query_sql,
            *query_span,
            *kind,
            context,
            session,
            cancel,
            shutdown,
            startup_epoch_micros,
            &mut admission,
        ),
    };
    admission.release();
    result
}

#[allow(clippy::too_many_arguments)]
fn execute_copy_out_table(
    socket: &mut PgTransport,
    sql: &str,
    stmt: &CopyStatement,
    relation: &CopyRelationName,
    columns: Option<&CopyColumnList>,
    context: &dyn TiDBContext,
    session: &mut PgSession,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    admission: &mut CopyOutAdmissionGuard,
) -> io::Result<CopyExecutionOutcome> {
    let budget = admission.budget();
    let total_deadline = Instant::now().checked_add(budget.max_total_duration);
    if is_copy_out_shutdown(shutdown) {
        admission.release();
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        admission.release();
        return write_copy_out_pre_h_cancel_error(socket, shutdown);
    }

    if let Err(error) = session.effective_explicit_path(context) {
        admission.release();
        return write_copy_out_pre_h_error(socket, sqlstate(&error), &error.to_string(), shutdown);
    }

    let encoding = match stmt.options.effective_encoding(session.client_encoding()) {
        Ok(encoding) => encoding,
        Err(error) => {
            admission.release();
            return write_copy_out_pre_h_error_position(
                socket,
                error.state,
                &error.message,
                error.pg_position(sql),
                shutdown,
            );
        }
    };

    let database = relation.database.as_ref().map(|ident| ident.value.clone());
    let schema = relation.schema.as_ref().map(|ident| ident.value.clone());
    let table = relation.table.value.clone();
    let col_list = columns.map(|list| {
        list.columns
            .iter()
            .map(|ident| (ident.value.clone(), ident.quoted))
            .collect::<Vec<_>>()
    });

    let descriptor = match context.pg_copy_out_begin(database, schema, table, col_list) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            admission.release();
            if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
                socket.mark_framing_broken();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            let state = sqlstate(&error);
            if state == "57014" {
                return write_copy_out_pre_h_cancel_error(socket, shutdown);
            }
            let pos = if matches!(state, "42P01" | "3F000" | "42809" | "0A000") {
                relation.span.pg_position(sql)
            } else {
                None
            };
            return write_copy_out_pre_h_error_position(
                socket,
                state,
                &error.to_string(),
                pos,
                shutdown,
            );
        }
    };

    let mut guard = CopyOutCloseGuard::new(context);

    if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
        guard.close();
        admission.release();
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }

    #[cfg(test)]
    if let Some((state, message)) =
        take_copy_out_fault(Some(relation.table.value.as_str()), true, 0, true)
    {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(socket, state, &message, shutdown);
    }

    let column_oids =
        match crate::pg_result::copy_out_column_oids(&descriptor.columns, &descriptor.native_types)
        {
            Ok(oids) => oids,
            Err(error) => {
                guard.close();
                admission.release();
                return write_copy_out_pre_h_error(
                    socket,
                    crate::pg_result::encoding_sqlstate(&error),
                    &error.to_string(),
                    shutdown,
                );
            }
        };

    if column_oids.len() > budget.max_fields {
        admission.record_rejection();
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(
            socket,
            CopyOutBudgetError::FieldsExceeded.sqlstate(),
            CopyOutBudgetError::FieldsExceeded.message(),
            shutdown,
        );
    }

    let is_binary = stmt.options.effective_format() == CopyFormat::Binary;
    if is_binary
        && let Err(error) =
            crate::pg_result::validate_copy_binary_columns(&column_oids, &descriptor.native_types)
    {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(
            socket,
            crate::pg_result::encoding_sqlstate(&error),
            &error.to_string(),
            shutdown,
        );
    }

    let interval_style = if is_binary {
        Default::default()
    } else {
        match crate::pg_result::interval_style_for_native_types(&descriptor.native_types, context) {
            Ok(style) => style,
            Err(error) => {
                guard.close();
                admission.release();
                return write_copy_out_pre_h_error(
                    socket,
                    sqlstate(&error),
                    &error.to_string(),
                    shutdown,
                );
            }
        }
    };

    let (mut encoder, header_payload) = match CopyOutEncoder::from_options(
        &stmt.options,
        &descriptor.columns,
        Some(relation.table.value.as_str()),
        encoding,
        budget,
    ) {
        Ok(pair) => pair,
        Err(error) => {
            if error.state == "54000" {
                admission.record_rejection();
            }
            guard.close();
            admission.release();
            return write_copy_out_pre_h_error_position(
                socket,
                error.state,
                &error.message,
                error.pg_position(sql),
                shutdown,
            );
        }
    };

    if let Some(ref header) = header_payload
        && header.len() > budget.max_total_output_bytes
    {
        admission.record_rejection();
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(
            socket,
            CopyOutBudgetError::TotalOutputBytesExceeded.sqlstate(),
            CopyOutBudgetError::TotalOutputBytesExceeded.message(),
            shutdown,
        );
    }

    #[cfg(test)]
    if let Some((state, message)) =
        take_copy_out_fault(Some(relation.table.value.as_str()), true, 0, false)
    {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(socket, state, &message, shutdown);
    }

    let response_body = match encode_copy_out_response(column_oids.len(), encoder.is_binary()) {
        Ok(body) => body,
        Err(error) => {
            guard.close();
            admission.release();
            return write_copy_out_pre_h_error(socket, error.state, &error.message, shutdown);
        }
    };

    if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
        guard.close();
        admission.release();
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_cancel_error(socket, shutdown);
    }

    let mut stream =
        match CopyOutSocket::enter(socket, Some(budget.max_write_stall_duration), total_deadline) {
            Ok(stream) => stream,
            Err(err) => {
                guard.close();
                admission.release();
                if is_copy_out_shutdown(shutdown) {
                    return Ok(CopyExecutionOutcome::Terminate);
                }
                return Err(err);
            }
        };

    match stream.write_cancellable(b'H', &response_body, cancel, shutdown, Some(&*admission))? {
        CancellableWriteOutcome::Written => {}
        CancellableWriteOutcome::CancelledClean => {
            guard.close();
            admission.release();
            return stream.write_cancel_error_outcome(shutdown);
        }
        CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
            guard.close();
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
    }
    if let Some(header) = header_payload {
        if stream.total_deadline_exceeded() {
            admission.record_rejection();
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                CopyOutBudgetError::TotalDurationExceeded.message(),
                shutdown,
            );
        }
        if let Err(budget_err) =
            admission.update_buffered_bytes(0, header.len().saturating_add(5))
        {
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        if let Err(budget_err) = admission.reserve_output_bytes(header.len(), 0) {
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        let header_res =
            stream.write_cancellable(b'd', &header, cancel, shutdown, Some(&*admission))?;
        drop(header);
        admission.clear_in_flight_bytes();
        match header_res {
            CancellableWriteOutcome::Written => {}
            CancellableWriteOutcome::CancelledClean => {
                guard.close();
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
                guard.close();
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
        }
    }

    #[cfg(test)]
    maybe_pause_copy_out_barrier(
        stream.socket,
        Some(relation.table.value.as_str()),
        CopyOutBarrierPoint::ActiveReadBeforeFirstBatch,
        0,
        cancel,
        shutdown,
    )?;

    let mut copied_rows = 0u64;
    let mut encoded_fields: Vec<Option<Vec<u8>>> = Vec::with_capacity(column_oids.len());
    let batch_rows = budget.max_batch_rows.max(1);
    #[cfg(test)]
    let mut batch_index = 0usize;

    loop {
        if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
            guard.close();
            admission.release();
            stream.mark_framing_broken();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        if cancel.is_cancelled() {
            guard.close();
            admission.release();
            return stream.write_cancel_error_outcome(shutdown);
        }
        if stream.total_deadline_exceeded() {
            admission.record_rejection();
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                CopyOutBudgetError::TotalDurationExceeded.message(),
                shutdown,
            );
        }

        #[cfg(test)]
        if let Some((state, message)) = take_copy_out_fault(
            Some(relation.table.value.as_str()),
            false,
            copied_rows,
            true,
        ) {
            guard.close();
            admission.release();
            return stream.write_error_outcome(state, &message, shutdown);
        }

        let batch = match context.pg_copy_out_next_batch(batch_rows) {
            Ok(batch) => batch,
            Err(error) => {
                guard.close();
                admission.release();
                if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                    stream.mark_framing_broken();
                    return Ok(CopyExecutionOutcome::Terminate);
                }
                let state = sqlstate(&error);
                if state == "57014" {
                    return stream.write_cancel_error_outcome(shutdown);
                }
                return stream.write_error_outcome(state, &error.to_string(), shutdown);
            }
        };

        if batch.is_empty() {
            break;
        }

        let mut remaining_batch_bytes = estimate_copy_out_batch_bytes(&batch);
        if let Err(budget_err) = admission.update_buffered_bytes(remaining_batch_bytes, 0) {
            drop(batch);
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }

        for row in batch {
            if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                guard.close();
                admission.release();
                stream.mark_framing_broken();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            if cancel.is_cancelled() {
                guard.close();
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            if stream.total_deadline_exceeded() {
                admission.record_rejection();
                guard.close();
                admission.release();
                return stream.write_error_outcome(
                    CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                    CopyOutBudgetError::TotalDurationExceeded.message(),
                    shutdown,
                );
            }
            #[cfg(test)]
            if let Some((state, message)) = take_copy_out_fault(
                Some(relation.table.value.as_str()),
                false,
                copied_rows,
                true,
            ) {
                guard.close();
                admission.release();
                return stream.write_error_outcome(state, &message, shutdown);
            }
            #[cfg(test)]
            if let Some((state, message)) = take_copy_out_fault(
                Some(relation.table.value.as_str()),
                false,
                copied_rows,
                false,
            ) {
                guard.close();
                admission.release();
                return stream.write_error_outcome(state, &message, shutdown);
            }
            let row_bytes = estimate_copy_out_row_bytes(&row);
            remaining_batch_bytes = remaining_batch_bytes.saturating_sub(row_bytes);
            match encode_and_write_copy_out_row(
                &mut stream,
                row,
                remaining_batch_bytes,
                &column_oids,
                &descriptor.native_types,
                interval_style,
                &mut encoder,
                &mut encoded_fields,
                cancel,
                shutdown,
                admission,
                #[cfg(test)]
                Some(relation.table.value.as_str()),
                #[cfg(test)]
                copied_rows,
            )? {
                CopyOutRowWriteOutcome::Written => {}
                CopyOutRowWriteOutcome::EncodeError(state, message) => {
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(state, &message, shutdown);
                }
                CopyOutRowWriteOutcome::BudgetError(budget_err) => {
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(
                        budget_err.sqlstate(),
                        budget_err.message(),
                        shutdown,
                    );
                }
                CopyOutRowWriteOutcome::CancelledClean => {
                    guard.close();
                    admission.release();
                    return stream.write_cancel_error_outcome(shutdown);
                }
                CopyOutRowWriteOutcome::CancelledPartial | CopyOutRowWriteOutcome::Shutdown => {
                    guard.close();
                    admission.release();
                    return Ok(CopyExecutionOutcome::Terminate);
                }
            }
            copied_rows += 1;
            #[cfg(test)]
            maybe_pause_copy_out_barrier(
                stream.socket,
                Some(relation.table.value.as_str()),
                CopyOutBarrierPoint::AfterRowEmitted {
                    after_rows: copied_rows,
                },
                copied_rows,
                cancel,
                shutdown,
            )?;
        }
        admission.clear_buffered_bytes();
        #[cfg(test)]
        {
            batch_index += 1;
            maybe_pause_copy_out_scan(
                stream.socket,
                Some(relation.table.value.as_str()),
                batch_index,
                copied_rows,
                cancel,
                shutdown,
            )?;
        }
    }

    guard.close();
    admission.clear_buffered_bytes();
    #[cfg(test)]
    maybe_pause_copy_out_barrier(
        stream.socket,
        Some(relation.table.value.as_str()),
        CopyOutBarrierPoint::AfterLastRowBeforeCopyDone,
        copied_rows,
        cancel,
        shutdown,
    )?;
    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
        admission.release();
        stream.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        admission.release();
        return stream.write_cancel_error_outcome(shutdown);
    }
    if stream.total_deadline_exceeded() {
        admission.record_rejection();
        admission.release();
        return stream.write_error_outcome(
            CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
            CopyOutBudgetError::TotalDurationExceeded.message(),
            shutdown,
        );
    }

    let trailer = match encoder.finish_trailer_checked() {
        Ok(trailer) => trailer,
        Err(error) => {
            if error.state == "54000" {
                admission.record_rejection();
            }
            admission.release();
            return stream.write_error_outcome(error.state, &error.message, shutdown);
        }
    };
    if let Some(trailer) = trailer {
        if let Err(budget_err) =
            admission.update_buffered_bytes(0, trailer.len().saturating_add(5))
        {
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        if let Err(budget_err) = admission.reserve_output_bytes(trailer.len(), 0) {
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        let trailer_res =
            stream.write_cancellable(b'd', &trailer, cancel, shutdown, Some(&*admission))?;
        drop(trailer);
        admission.clear_in_flight_bytes();
        match trailer_res {
            CancellableWriteOutcome::Written => {}
            CancellableWriteOutcome::CancelledClean => {
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
        }
    }
    if stream.total_deadline_exceeded() {
        admission.record_rejection();
        admission.release();
        return stream.write_error_outcome(
            CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
            CopyOutBudgetError::TotalDurationExceeded.message(),
            shutdown,
        );
    }
    match stream.write_cancellable(b'c', &[], cancel, shutdown, Some(&*admission))? {
        CancellableWriteOutcome::Written => {}
        CancellableWriteOutcome::CancelledClean => {
            admission.release();
            return stream.write_cancel_error_outcome(shutdown);
        }
        CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
    }
    #[cfg(test)]
    maybe_pause_copy_out_barrier(
        stream.socket,
        Some(relation.table.value.as_str()),
        CopyOutBarrierPoint::AfterCopyDoneBeforeComplete,
        copied_rows,
        cancel,
        shutdown,
    )?;
    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
        admission.release();
        stream.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    admission.release();
    stream.write_complete(copied_rows, shutdown)
}

#[allow(clippy::too_many_arguments)]
fn execute_copy_out_query(
    socket: &mut PgTransport,
    sql: &str,
    stmt: &CopyStatement,
    query_sql: &str,
    query_span: SourceSpan,
    kind: CopyQueryKind,
    context: &dyn TiDBContext,
    session: &mut PgSession,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    startup_epoch_micros: u128,
    admission: &mut CopyOutAdmissionGuard,
) -> io::Result<CopyExecutionOutcome> {
    let budget = admission.budget();
    let total_deadline = Instant::now().checked_add(budget.max_total_duration);
    if is_copy_out_shutdown(shutdown) {
        admission.release();
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    let outer_prefix_chars = sql
        .get(..query_span.start)
        .map_or(0, |prefix| prefix.chars().count());
    let prepared = match prepare_copy_out_query(
        sql,
        stmt,
        query_sql,
        query_span,
        kind,
        context,
        session,
        cancel,
        startup_epoch_micros,
    ) {
        Ok(prepared) => prepared,
        Err(err) => {
            admission.release();
            if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
                socket.mark_framing_broken();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            return match err {
                CopyOutQueryError::Copy(error) => write_copy_out_pre_h_error_position(
                    socket,
                    error.state,
                    &error.message,
                    error.pg_position(sql),
                    shutdown,
                ),
                CopyOutQueryError::Parse {
                    state,
                    message,
                    position,
                    hint,
                    detail,
                } => write_copy_out_pre_h_function_error(
                    socket, state, &message, position, hint, detail, shutdown,
                ),
                CopyOutQueryError::Conn(error) => write_copy_out_pre_h_query_conn_error(
                    socket,
                    &error,
                    query_sql,
                    outer_prefix_chars,
                    shutdown,
                ),
                CopyOutQueryError::Encoding(error) => write_copy_out_pre_h_error(
                    socket,
                    crate::pg_result::encoding_sqlstate(&error),
                    &error.to_string(),
                    shutdown,
                ),
            };
        }
    };

    let PreparedCopyOutQuery {
        result,
        column_oids,
        interval_style,
        encoding,
        notices,
        mut guard,
    } = prepared;

    if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
        guard.close();
        admission.release();
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }

    if column_oids.len() > budget.max_fields {
        admission.record_rejection();
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(
            socket,
            CopyOutBudgetError::FieldsExceeded.sqlstate(),
            CopyOutBudgetError::FieldsExceeded.message(),
            shutdown,
        );
    }

    #[cfg(test)]
    if let Some((state, message)) = take_copy_out_fault(None, true, 0, true) {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(socket, state, &message, shutdown);
    }

    let QueryResult {
        columns: result_columns,
        native_types: result_native_types,
        rows: result_rows,
        ..
    } = result;

    let (mut encoder, header_payload) =
        match CopyOutEncoder::from_options(&stmt.options, &result_columns, None, encoding, budget) {
            Ok(pair) => pair,
            Err(error) => {
                if error.state == "54000" {
                    admission.record_rejection();
                }
                guard.close();
                admission.release();
                return write_copy_out_pre_h_error_position(
                    socket,
                    error.state,
                    &error.message,
                    error.pg_position(sql),
                    shutdown,
                );
            }
        };

    if let Some(ref header) = header_payload
        && header.len() > budget.max_total_output_bytes
    {
        admission.record_rejection();
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(
            socket,
            CopyOutBudgetError::TotalOutputBytesExceeded.sqlstate(),
            CopyOutBudgetError::TotalOutputBytesExceeded.message(),
            shutdown,
        );
    }

    #[cfg(test)]
    if let Some((state, message)) = take_copy_out_fault(None, true, 0, false) {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_error(socket, state, &message, shutdown);
    }

    let response_body = match encode_copy_out_response(column_oids.len(), encoder.is_binary()) {
        Ok(body) => body,
        Err(error) => {
            guard.close();
            admission.release();
            return write_copy_out_pre_h_error(socket, error.state, &error.message, shutdown);
        }
    };

    if is_copy_out_shutdown(shutdown) || !socket.is_peer_alive() {
        guard.close();
        admission.release();
        socket.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        guard.close();
        admission.release();
        return write_copy_out_pre_h_cancel_error(socket, shutdown);
    }

    let mut stream =
        match CopyOutSocket::enter(socket, Some(budget.max_write_stall_duration), total_deadline) {
            Ok(stream) => stream,
            Err(err) => {
                guard.close();
                admission.release();
                if is_copy_out_shutdown(shutdown) {
                    return Ok(CopyExecutionOutcome::Terminate);
                }
                return Err(err);
            }
        };

    for (tag, body) in &notices {
        match stream.write_cancellable(*tag, body, cancel, shutdown, Some(&*admission))? {
            CancellableWriteOutcome::Written => {}
            CancellableWriteOutcome::CancelledClean => {
                guard.close();
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
                guard.close();
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
        }
    }

    match stream.write_cancellable(b'H', &response_body, cancel, shutdown, Some(&*admission))? {
        CancellableWriteOutcome::Written => {}
        CancellableWriteOutcome::CancelledClean => {
            guard.close();
            admission.release();
            return stream.write_cancel_error_outcome(shutdown);
        }
        CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
            guard.close();
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
    }
    if let Some(header) = header_payload {
        if stream.total_deadline_exceeded() {
            admission.record_rejection();
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                CopyOutBudgetError::TotalDurationExceeded.message(),
                shutdown,
            );
        }
        if let Err(budget_err) =
            admission.update_buffered_bytes(0, header.len().saturating_add(5))
        {
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        if let Err(budget_err) = admission.reserve_output_bytes(header.len(), 0) {
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        let header_res =
            stream.write_cancellable(b'd', &header, cancel, shutdown, Some(&*admission))?;
        drop(header);
        admission.clear_in_flight_bytes();
        match header_res {
            CancellableWriteOutcome::Written => {}
            CancellableWriteOutcome::CancelledClean => {
                guard.close();
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
                guard.close();
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
        }
    }

    let mut copied_rows = 0u64;
    let mut encoded_fields: Vec<Option<Vec<u8>>> = Vec::with_capacity(column_oids.len());

    let streaming_source = guard.result_set.clone();
    if let Some(source) = streaming_source {
        drop(result_rows);
        #[cfg(test)]
        maybe_pause_copy_out_barrier(
            stream.socket,
            None,
            CopyOutBarrierPoint::ActiveReadBeforeFirstBatch,
            0,
            cancel,
            shutdown,
        )?;
        #[cfg(test)]
        let mut chunk_index = 0usize;
        loop {
            if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                drop(source);
                guard.close();
                admission.release();
                stream.mark_framing_broken();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            if cancel.is_cancelled() {
                drop(source);
                guard.close();
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            if stream.total_deadline_exceeded() {
                admission.record_rejection();
                drop(source);
                guard.close();
                admission.release();
                return stream.write_error_outcome(
                    CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                    CopyOutBudgetError::TotalDurationExceeded.message(),
                    shutdown,
                );
            }

            #[cfg(test)]
            if let Some((state, message)) = take_copy_out_fault(None, false, copied_rows, true) {
                drop(source);
                guard.close();
                admission.release();
                return stream.write_error_outcome(state, &message, shutdown);
            }

            let batch = match source.next_chunk() {
                Ok(batch) => batch,
                Err(error) => {
                    drop(source);
                    guard.close();
                    admission.release();
                    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                        stream.mark_framing_broken();
                        return Ok(CopyExecutionOutcome::Terminate);
                    }
                    return stream.write_query_conn_error_outcome(
                        &error,
                        query_sql,
                        outer_prefix_chars,
                        shutdown,
                    );
                }
            };

            if batch.is_empty() {
                break;
            }

            let mut remaining_batch_bytes = estimate_copy_out_batch_bytes(&batch);
            if let Err(budget_err) = admission.update_buffered_bytes(remaining_batch_bytes, 0) {
                drop(batch);
                drop(source);
                guard.close();
                admission.release();
                return stream.write_error_outcome(
                    budget_err.sqlstate(),
                    budget_err.message(),
                    shutdown,
                );
            }

            for row in batch {
                if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                    drop(source);
                    guard.close();
                    admission.release();
                    stream.mark_framing_broken();
                    return Ok(CopyExecutionOutcome::Terminate);
                }
                if cancel.is_cancelled() {
                    drop(source);
                    guard.close();
                    admission.release();
                    return stream.write_cancel_error_outcome(shutdown);
                }
                if stream.total_deadline_exceeded() {
                    admission.record_rejection();
                    drop(source);
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(
                        CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                        CopyOutBudgetError::TotalDurationExceeded.message(),
                        shutdown,
                    );
                }
                #[cfg(test)]
                if let Some((state, message)) = take_copy_out_fault(None, false, copied_rows, true)
                {
                    drop(source);
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(state, &message, shutdown);
                }
                #[cfg(test)]
                if let Some((state, message)) = take_copy_out_fault(None, false, copied_rows, false)
                {
                    drop(source);
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(state, &message, shutdown);
                }
                let row_bytes = estimate_copy_out_row_bytes(&row);
                remaining_batch_bytes = remaining_batch_bytes.saturating_sub(row_bytes);
                match encode_and_write_copy_out_row(
                    &mut stream,
                    row,
                    remaining_batch_bytes,
                    &column_oids,
                    &result_native_types,
                    interval_style,
                    &mut encoder,
                    &mut encoded_fields,
                    cancel,
                    shutdown,
                    admission,
                    #[cfg(test)]
                    None,
                    #[cfg(test)]
                    copied_rows,
                )? {
                    CopyOutRowWriteOutcome::Written => {}
                    CopyOutRowWriteOutcome::EncodeError(state, message) => {
                        drop(source);
                        guard.close();
                        admission.release();
                        return stream.write_error_outcome(state, &message, shutdown);
                    }
                    CopyOutRowWriteOutcome::BudgetError(budget_err) => {
                        drop(source);
                        guard.close();
                        admission.release();
                        return stream.write_error_outcome(
                            budget_err.sqlstate(),
                            budget_err.message(),
                            shutdown,
                        );
                    }
                    CopyOutRowWriteOutcome::CancelledClean => {
                        drop(source);
                        guard.close();
                        admission.release();
                        return stream.write_cancel_error_outcome(shutdown);
                    }
                    CopyOutRowWriteOutcome::CancelledPartial | CopyOutRowWriteOutcome::Shutdown => {
                        drop(source);
                        guard.close();
                        admission.release();
                        return Ok(CopyExecutionOutcome::Terminate);
                    }
                }
                copied_rows += 1;
                #[cfg(test)]
                maybe_pause_copy_out_barrier(
                    stream.socket,
                    None,
                    CopyOutBarrierPoint::AfterRowEmitted {
                        after_rows: copied_rows,
                    },
                    copied_rows,
                    cancel,
                    shutdown,
                )?;
            }
            admission.clear_buffered_bytes();
            #[cfg(test)]
            {
                chunk_index += 1;
                maybe_pause_copy_out_scan(
                    stream.socket,
                    None,
                    chunk_index,
                    copied_rows,
                    cancel,
                    shutdown,
                )?;
            }
        }
        drop(source);
        if let Err(error) = guard.finish_and_close() {
            admission.release();
            if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                stream.mark_framing_broken();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            return stream.write_query_conn_error_outcome(
                &error,
                query_sql,
                outer_prefix_chars,
                shutdown,
            );
        }
    } else {
        #[cfg(test)]
        maybe_pause_copy_out_barrier(
            stream.socket,
            None,
            CopyOutBarrierPoint::ActiveReadBeforeFirstBatch,
            0,
            cancel,
            shutdown,
        )?;
        if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
            drop(result_rows);
            guard.close();
            admission.release();
            stream.mark_framing_broken();
            return Ok(CopyExecutionOutcome::Terminate);
        }
        if cancel.is_cancelled() {
            drop(result_rows);
            guard.close();
            admission.release();
            return stream.write_cancel_error_outcome(shutdown);
        }
        let mut remaining_batch_bytes = estimate_copy_out_batch_bytes(&result_rows);
        if let Err(budget_err) = admission.update_buffered_bytes(remaining_batch_bytes, 0) {
            drop(result_rows);
            guard.close();
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        for row in result_rows {
            if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
                guard.close();
                admission.release();
                stream.mark_framing_broken();
                return Ok(CopyExecutionOutcome::Terminate);
            }
            if cancel.is_cancelled() {
                guard.close();
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            if stream.total_deadline_exceeded() {
                admission.record_rejection();
                guard.close();
                admission.release();
                return stream.write_error_outcome(
                    CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
                    CopyOutBudgetError::TotalDurationExceeded.message(),
                    shutdown,
                );
            }
            #[cfg(test)]
            if let Some((state, message)) = take_copy_out_fault(None, false, copied_rows, true) {
                guard.close();
                admission.release();
                return stream.write_error_outcome(state, &message, shutdown);
            }
            #[cfg(test)]
            if let Some((state, message)) = take_copy_out_fault(None, false, copied_rows, false) {
                guard.close();
                admission.release();
                return stream.write_error_outcome(state, &message, shutdown);
            }
            let row_bytes = estimate_copy_out_row_bytes(&row);
            remaining_batch_bytes = remaining_batch_bytes.saturating_sub(row_bytes);
            match encode_and_write_copy_out_row(
                &mut stream,
                row,
                remaining_batch_bytes,
                &column_oids,
                &result_native_types,
                interval_style,
                &mut encoder,
                &mut encoded_fields,
                cancel,
                shutdown,
                admission,
                #[cfg(test)]
                None,
                #[cfg(test)]
                copied_rows,
            )? {
                CopyOutRowWriteOutcome::Written => {}
                CopyOutRowWriteOutcome::EncodeError(state, message) => {
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(state, &message, shutdown);
                }
                CopyOutRowWriteOutcome::BudgetError(budget_err) => {
                    guard.close();
                    admission.release();
                    return stream.write_error_outcome(
                        budget_err.sqlstate(),
                        budget_err.message(),
                        shutdown,
                    );
                }
                CopyOutRowWriteOutcome::CancelledClean => {
                    guard.close();
                    admission.release();
                    return stream.write_cancel_error_outcome(shutdown);
                }
                CopyOutRowWriteOutcome::CancelledPartial | CopyOutRowWriteOutcome::Shutdown => {
                    guard.close();
                    admission.release();
                    return Ok(CopyExecutionOutcome::Terminate);
                }
            }
            copied_rows += 1;
            #[cfg(test)]
            maybe_pause_copy_out_barrier(
                stream.socket,
                None,
                CopyOutBarrierPoint::AfterRowEmitted {
                    after_rows: copied_rows,
                },
                copied_rows,
                cancel,
                shutdown,
            )?;
        }
        guard.close();
    }

    admission.clear_buffered_bytes();
    #[cfg(test)]
    maybe_pause_copy_out_barrier(
        stream.socket,
        None,
        CopyOutBarrierPoint::AfterLastRowBeforeCopyDone,
        copied_rows,
        cancel,
        shutdown,
    )?;
    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
        admission.release();
        stream.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    if cancel.is_cancelled() {
        admission.release();
        return stream.write_cancel_error_outcome(shutdown);
    }
    if stream.total_deadline_exceeded() {
        admission.record_rejection();
        admission.release();
        return stream.write_error_outcome(
            CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
            CopyOutBudgetError::TotalDurationExceeded.message(),
            shutdown,
        );
    }

    let trailer = match encoder.finish_trailer_checked() {
        Ok(trailer) => trailer,
        Err(error) => {
            if error.state == "54000" {
                admission.record_rejection();
            }
            admission.release();
            return stream.write_error_outcome(error.state, &error.message, shutdown);
        }
    };
    if let Some(trailer) = trailer {
        if let Err(budget_err) =
            admission.update_buffered_bytes(0, trailer.len().saturating_add(5))
        {
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        if let Err(budget_err) = admission.reserve_output_bytes(trailer.len(), 0) {
            admission.release();
            return stream.write_error_outcome(
                budget_err.sqlstate(),
                budget_err.message(),
                shutdown,
            );
        }
        let trailer_res =
            stream.write_cancellable(b'd', &trailer, cancel, shutdown, Some(&*admission))?;
        drop(trailer);
        admission.clear_in_flight_bytes();
        match trailer_res {
            CancellableWriteOutcome::Written => {}
            CancellableWriteOutcome::CancelledClean => {
                admission.release();
                return stream.write_cancel_error_outcome(shutdown);
            }
            CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
                admission.release();
                return Ok(CopyExecutionOutcome::Terminate);
            }
        }
    }
    if stream.total_deadline_exceeded() {
        admission.record_rejection();
        admission.release();
        return stream.write_error_outcome(
            CopyOutBudgetError::TotalDurationExceeded.sqlstate(),
            CopyOutBudgetError::TotalDurationExceeded.message(),
            shutdown,
        );
    }
    match stream.write_cancellable(b'c', &[], cancel, shutdown, Some(&*admission))? {
        CancellableWriteOutcome::Written => {}
        CancellableWriteOutcome::CancelledClean => {
            admission.release();
            return stream.write_cancel_error_outcome(shutdown);
        }
        CancellableWriteOutcome::CancelledPartial | CancellableWriteOutcome::Shutdown => {
            admission.release();
            return Ok(CopyExecutionOutcome::Terminate);
        }
    }
    #[cfg(test)]
    maybe_pause_copy_out_barrier(
        stream.socket,
        None,
        CopyOutBarrierPoint::AfterCopyDoneBeforeComplete,
        copied_rows,
        cancel,
        shutdown,
    )?;
    if is_copy_out_shutdown(shutdown) || !stream.socket.is_peer_alive() {
        admission.release();
        stream.mark_framing_broken();
        return Ok(CopyExecutionOutcome::Terminate);
    }
    admission.release();
    stream.write_complete(copied_rows, shutdown)
}
