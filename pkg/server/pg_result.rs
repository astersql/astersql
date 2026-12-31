// Copyright 2026 AsterSQL.
//! PostgreSQL query adaptation and engine-derived text/binary result encoding.
use crate::conn::{ColumnInfo, NativeType, QueryResult, Value};
use crate::pg_conn::write_message_with_max_frame_bytes;
use astersql_parser_ast as ast;
use std::io::{self, IoSlice, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Frozen PostgreSQL output-path budget baseline derived from Task 16
/// materialization & first-row latency measurements (policy version
/// `pg18-lifecycle-task16-v1`). Downstream tasks (23, 25, 26, 27, 28, 29, 30)
/// consume these frozen units, scopes, and deadlines; Task 16 itself performs
/// observation and baseline measurement only and does not alter execution.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgFrozenOutputBudgetSpec {
    pub(crate) policy_version: &'static str,
    /// Per-field encoded byte ceiling (bytes, per-frame scope, pre-alloc reject).
    pub(crate) max_output_field_bytes: usize,
    /// Per-DataRow encoded byte ceiling (bytes, per-frame scope, pre-row reject).
    pub(crate) max_output_row_bytes: usize,
    /// Single wire-frame payload ceiling (bytes, per-frame scope, checked_add/u32).
    pub(crate) max_output_frame_bytes: usize,
    /// Cumulative encoded output bytes per query / portal execution (bytes,
    /// per-query scope, rejected at a safe frame boundary without CommandComplete).
    pub(crate) max_cumulative_output_bytes: usize,
    /// Active portals per connection (count, per-connection scope, Bind reject).
    pub(crate) max_portals_per_conn: usize,
    /// Cached portal bytes per connection (bytes, per-connection scope, Bind/Execute reject).
    pub(crate) max_portal_cached_bytes_per_conn: usize,
    /// Pending unsent wire bytes per connection (bytes, per-connection scope,
    /// target ceiling for Task 27/28 bounded send buffer & backpressure).
    pub(crate) max_pending_send_bytes_per_conn: usize,
    /// Server-wide combined PG result materialization ceiling (bytes, global scope).
    pub(crate) max_global_materialized_bytes: usize,
    /// Total response send deadline per query/fetch (milliseconds, per-response scope).
    pub(crate) total_send_deadline_ms: u64,
    /// Maximum convergence deadline for releasing query/portal/send accounting on
    /// completion, error, cancel, EOF, or shutdown (milliseconds, global scope).
    pub(crate) resource_reclaim_deadline_ms: u64,
}

#[allow(dead_code)]
pub(crate) const PG_FROZEN_OUTPUT_BUDGET_SPEC: PgFrozenOutputBudgetSpec =
    PgFrozenOutputBudgetSpec {
        policy_version: "pg18-lifecycle-task16-v1",
        max_output_field_bytes: 16 * 1024 * 1024,
        max_output_row_bytes: 32 * 1024 * 1024,
        max_output_frame_bytes: 32 * 1024 * 1024,
        max_cumulative_output_bytes: 128 * 1024 * 1024,
        max_portals_per_conn: 64,
        max_portal_cached_bytes_per_conn: 64 * 1024 * 1024,
        max_pending_send_bytes_per_conn: 4 * 1024 * 1024,
        max_global_materialized_bytes: 512 * 1024 * 1024,
        total_send_deadline_ms: 30_000,
        resource_reclaim_deadline_ms: 5_000,
    };

/// Frozen PostgreSQL slow-read, pending-send buffer, and total response send
/// deadline specification established by Task 27 (`pg18-lifecycle-task27-v1`).
///
/// Task 27 performs controlled slow-read / pause-resume / real blocked-send
/// measurement and freezes these limits, units, scopes, enforcement stages,
/// and reclaim deadlines without changing backpressure behavior (Task 28) or
/// enforcing cumulative total send-deadline abort (Task 29).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgFrozenSlowReadBudgetSpec {
    pub(crate) policy_version: &'static str,
    /// Pending unsent wire bytes ceiling per connection (bytes, per-connection
    /// scope; enforced by Task 28 bounded send buffer / backpressure).
    pub(crate) max_pending_send_bytes_per_conn: usize,
    /// Server-wide pending unsent wire bytes ceiling across all connections
    /// (bytes, global scope; bounded by `max_global_materialized_bytes`).
    pub(crate) max_global_pending_send_bytes: usize,
    /// Total cumulative response send deadline per query / portal Execute
    /// (milliseconds, per-response scope; enforced by Task 29 even under
    /// sustained positive-rate slow reads — single socket write timeout is
    /// NOT a substitute).
    pub(crate) max_total_send_deadline_ms: u64,
    /// Existing per-socket blocking write timeout (`PG_IO_TIMEOUT`,
    /// milliseconds, per-syscall scope; distinct from
    /// `max_total_send_deadline_ms`).
    pub(crate) per_write_timeout_ms: u64,
    /// Minimum single frame write blocking duration counted as an observed
    /// OS-level blocked-send stall event (milliseconds).
    pub(crate) blocked_send_observation_threshold_ms: u64,
    /// Frozen fixed positive slow-read client rate used for Task 27/28/29
    /// measurement and regression (bytes/sec).
    pub(crate) slow_read_rate_bytes_per_sec: usize,
    /// Frozen client pause hold duration during the real blocked-send barrier
    /// (milliseconds; long enough to prove genuine kernel send-buffer stall
    /// while staying well below `per_write_timeout_ms` for clean recovery).
    pub(crate) pause_resume_hold_ms: u64,
    /// Maximum convergence deadline for reclaiming pending-send, query,
    /// portal, socket, context, and worker resources on completion, error,
    /// cancel, EOF, or shutdown (milliseconds, global scope).
    pub(crate) resource_reclaim_deadline_ms: u64,
    /// Target enforcement stage for `max_pending_send_bytes_per_conn` (Task 28).
    pub(crate) pending_send_enforcement_stage: &'static str,
    /// Target enforcement stage for `max_total_send_deadline_ms` (Task 29).
    pub(crate) total_send_deadline_enforcement_stage: &'static str,
}

#[allow(dead_code)]
pub(crate) const PG_FROZEN_SLOW_READ_BUDGET_SPEC: PgFrozenSlowReadBudgetSpec =
    PgFrozenSlowReadBudgetSpec {
        policy_version: "pg18-lifecycle-task27-v1",
        max_pending_send_bytes_per_conn:
            PG_FROZEN_OUTPUT_BUDGET_SPEC.max_pending_send_bytes_per_conn,
        max_global_pending_send_bytes: 64 * 1024 * 1024,
        max_total_send_deadline_ms: PG_FROZEN_OUTPUT_BUDGET_SPEC.total_send_deadline_ms,
        per_write_timeout_ms: 10_000,
        blocked_send_observation_threshold_ms: 50,
        slow_read_rate_bytes_per_sec: 512 * 1024,
        pause_resume_hold_ms: 250,
        resource_reclaim_deadline_ms: PG_FROZEN_OUTPUT_BUDGET_SPEC.resource_reclaim_deadline_ms,
        pending_send_enforcement_stage: "bounded_send_chunk_before_queue_growth",
        total_send_deadline_enforcement_stage: "response_send_loop_before_next_write_and_close",
    };

/// Active PostgreSQL output field, row, and single wire-frame byte ceilings
/// (defaults to `PG_FROZEN_OUTPUT_BUDGET_SPEC`, Task 25).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgOutputBoundsBudget {
    pub(crate) max_output_field_bytes: usize,
    pub(crate) max_output_row_bytes: usize,
    pub(crate) max_output_frame_bytes: usize,
}

impl Default for PgOutputBoundsBudget {
    fn default() -> Self {
        Self {
            max_output_field_bytes: PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_field_bytes,
            max_output_row_bytes: PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_row_bytes,
            max_output_frame_bytes: PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_frame_bytes,
        }
    }
}

/// Active PostgreSQL cumulative encoded `DataRow` output byte ceiling per
/// query / portal execution (defaults to `PG_FROZEN_OUTPUT_BUDGET_SPEC`,
/// Task 26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgCumulativeOutputBudget {
    pub(crate) max_cumulative_output_bytes: usize,
}

impl Default for PgCumulativeOutputBudget {
    fn default() -> Self {
        Self {
            max_cumulative_output_bytes: PG_FROZEN_OUTPUT_BUDGET_SPEC.max_cumulative_output_bytes,
        }
    }
}

/// Active PostgreSQL pending-send buffer and backpressure byte ceilings
/// (defaults to `PG_FROZEN_SLOW_READ_BUDGET_SPEC`, Task 28).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgPendingSendBudget {
    /// Maximum unsent wire bytes buffered in the pending-send queue per
    /// connection / response chunk (bytes; default 4 MiB).
    pub(crate) max_pending_send_bytes_per_conn: usize,
    /// Maximum unsent wire bytes buffered server-wide across all connections
    /// (bytes; default 64 MiB).
    pub(crate) max_global_pending_send_bytes: usize,
}

impl Default for PgPendingSendBudget {
    fn default() -> Self {
        Self {
            max_pending_send_bytes_per_conn:
                PG_FROZEN_SLOW_READ_BUDGET_SPEC.max_pending_send_bytes_per_conn,
            max_global_pending_send_bytes:
                PG_FROZEN_SLOW_READ_BUDGET_SPEC.max_global_pending_send_bytes,
        }
    }
}

impl PgPendingSendBudget {
    /// Maximum single chunk size that fits within both per-connection and
    /// server-wide pending-send ceilings.
    pub(crate) fn effective_chunk_limit(self) -> usize {
        self.max_pending_send_bytes_per_conn
            .min(self.max_global_pending_send_bytes)
    }
}

/// Which output-path size boundary rejected an encoding or framing operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PgOutputBoundKind {
    Field,
    Row,
    Frame,
    Cumulative,
    PendingSend,
}

/// Structured, bounded diagnostic error for PostgreSQL output field/row/frame
/// budget or integer-overflow rejections (SQLSTATE `54000`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PgOutputBoundError {
    pub(crate) kind: PgOutputBoundKind,
    pub(crate) message: &'static str,
}

impl std::fmt::Display for PgOutputBoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for PgOutputBoundError {}

/// Structured diagnostic error raised when an active PostgreSQL response is
/// cancelled at a clean complete-frame boundary during encoding or send
/// (SQLSTATE `57014`, connection remains framed and reusable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PgSendCancelledError;

impl std::fmt::Display for PgSendCancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Query execution was interrupted")
    }
}

impl std::error::Error for PgSendCancelledError {}

pub(crate) fn send_cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, PgSendCancelledError)
}

pub(crate) fn is_send_cancelled_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<PgSendCancelledError>())
        .is_some()
}

fn output_field_bound_error(message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        PgOutputBoundError {
            kind: PgOutputBoundKind::Field,
            message,
        },
    )
}

fn output_row_bound_error(message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        PgOutputBoundError {
            kind: PgOutputBoundKind::Row,
            message,
        },
    )
}

fn output_frame_bound_error(message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        PgOutputBoundError {
            kind: PgOutputBoundKind::Frame,
            message,
        },
    )
}

pub(crate) fn output_cumulative_bound_error(message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        PgOutputBoundError {
            kind: PgOutputBoundKind::Cumulative,
            message,
        },
    )
}

pub(crate) fn output_pending_send_bound_error(message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        PgOutputBoundError {
            kind: PgOutputBoundKind::PendingSend,
            message,
        },
    )
}

/// Validate that a single PostgreSQL wire frame (`5 + body_len`) fits within
/// both per-connection and server-wide pending-send ceilings before queuing it
/// for transmission (Task 28 L-1 / L / L+1 single-frame bound).
pub(crate) fn checked_pending_send_single_frame_bytes(
    frame_wire_bytes: usize,
    budget: PgPendingSendBudget,
) -> io::Result<()> {
    if frame_wire_bytes > budget.max_pending_send_bytes_per_conn {
        return Err(output_pending_send_bound_error(
            "PostgreSQL output frame exceeds per-connection pending send buffer budget",
        ));
    }
    if frame_wire_bytes > budget.max_global_pending_send_bytes {
        return Err(output_pending_send_bound_error(
            "PostgreSQL output frame exceeds global pending send buffer budget",
        ));
    }
    Ok(())
}

/// Accumulate a `DataRow` (`'D'`) wire-frame byte count (`5 + body_len`) into a
/// query or portal's cumulative encoded output byte total using checked
/// arithmetic before buffering or emitting the frame.
pub(crate) fn checked_cumulative_output_add_frame(
    current_cumulative_bytes: usize,
    frame_wire_bytes: usize,
    max_cumulative_output_bytes: usize,
) -> io::Result<usize> {
    let next = current_cumulative_bytes
        .checked_add(frame_wire_bytes)
        .ok_or_else(|| {
            output_cumulative_bound_error("PostgreSQL cumulative output byte length overflow")
        })?;
    if next > max_cumulative_output_bytes {
        return Err(output_cumulative_bound_error(
            "PostgreSQL query output exceeds cumulative byte budget",
        ));
    }
    Ok(next)
}

pub(crate) fn output_bound_error_kind(error: &io::Error) -> Option<PgOutputBoundKind> {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<PgOutputBoundError>())
        .map(|bound| bound.kind)
}

/// Validate a single PostgreSQL backend wire-frame payload length against
/// checked `usize` addition, `u32` wire length (`body_len + 4`), and the
/// configured `max_output_frame_bytes` payload ceiling before allocating or
/// writing any bytes.
pub(crate) fn checked_output_frame_wire_length(
    body_len: usize,
    max_output_frame_bytes: usize,
) -> io::Result<u32> {
    body_len.checked_add(5).ok_or_else(|| {
        output_frame_bound_error("PostgreSQL output frame wire length overflow")
    })?;
    let len_with_header = body_len.checked_add(4).ok_or_else(|| {
        output_frame_bound_error("PostgreSQL output frame length overflow")
    })?;
    let wire_len = u32::try_from(len_with_header).map_err(|_| {
        output_frame_bound_error("PostgreSQL output frame length exceeds u32 maximum")
    })?;
    if body_len > max_output_frame_bytes {
        return Err(output_frame_bound_error(
            "PostgreSQL output frame exceeds maximum byte budget",
        ));
    }
    Ok(wire_len)
}

/// Validate a single non-NULL `DataRow` field payload length against
/// PostgreSQL's signed `Int32` field-length wire limit (`i32::MAX`; `-1` is
/// reserved for SQL NULL) and `max_output_field_bytes` before growing buffers.
pub(crate) fn checked_output_field_length(
    field_bytes: usize,
    max_output_field_bytes: usize,
) -> io::Result<i32> {
    let wire_len = i32::try_from(field_bytes).map_err(|_| {
        output_field_bound_error("PostgreSQL output field length exceeds i32 maximum")
    })?;
    if field_bytes > max_output_field_bytes {
        return Err(output_field_bound_error(
            "PostgreSQL output field exceeds maximum byte budget",
        ));
    }
    Ok(wire_len)
}

/// Compute and validate the exact hex-encoded text `bytea` field byte length
/// (`2 + 2 * raw_bytes_len`) using checked arithmetic before allocating.
pub(crate) fn checked_output_bytea_text_field_length(
    raw_bytes_len: usize,
    max_output_field_bytes: usize,
) -> io::Result<(usize, i32)> {
    let doubled = raw_bytes_len
        .checked_mul(2)
        .ok_or_else(|| output_field_bound_error("PostgreSQL output field length overflow"))?;
    let encoded_len = doubled
        .checked_add(2)
        .ok_or_else(|| output_field_bound_error("PostgreSQL output field length overflow"))?;
    let wire_len = checked_output_field_length(encoded_len, max_output_field_bytes)?;
    Ok((encoded_len, wire_len))
}

/// Compute the baseline encoded `DataRow` body byte size (`2 + 4 * cols`,
/// covering the `Int16` column count and every column's `Int32` length word,
/// including NULL/empty fields) and validate it against `max_output_row_bytes`,
/// `max_output_frame_bytes`, and `u32` wire framing before allocating row storage.
pub(crate) fn checked_output_row_base_bytes(
    column_count: usize,
    budget: PgOutputBoundsBudget,
) -> io::Result<usize> {
    count(column_count)?;
    let headers_bytes = column_count
        .checked_mul(4)
        .ok_or_else(|| output_row_bound_error("PostgreSQL output row length overflow"))?;
    let base_bytes = 2usize
        .checked_add(headers_bytes)
        .ok_or_else(|| output_row_bound_error("PostgreSQL output row length overflow"))?;
    if base_bytes > budget.max_output_row_bytes {
        return Err(output_row_bound_error(
            "PostgreSQL output row exceeds maximum byte budget",
        ));
    }
    checked_output_frame_wire_length(base_bytes, budget.max_output_frame_bytes)?;
    Ok(base_bytes)
}

/// Accumulate a single field into a `DataRow` encoded body byte length using
/// checked arithmetic before allocating or appending field bytes.
///
/// `current_row_bytes` starts from `checked_output_row_base_bytes(column_count, budget)`
/// (which already includes the 2-byte column count and every column's 4-byte
/// length header) and adds `field_bytes` (`None` for SQL NULL = 0 payload bytes).
pub(crate) fn checked_output_row_add_field(
    current_row_bytes: usize,
    field_bytes: Option<usize>,
    budget: PgOutputBoundsBudget,
) -> io::Result<usize> {
    let payload_bytes = match field_bytes {
        None => 0,
        Some(len) => {
            checked_output_field_length(len, budget.max_output_field_bytes)?;
            len
        }
    };
    let next_row_bytes = current_row_bytes
        .checked_add(payload_bytes)
        .ok_or_else(|| output_row_bound_error("PostgreSQL output row length overflow"))?;
    if next_row_bytes > budget.max_output_row_bytes {
        return Err(output_row_bound_error(
            "PostgreSQL output row exceeds maximum byte budget",
        ));
    }
    checked_output_frame_wire_length(next_row_bytes, budget.max_output_frame_bytes)?;
    Ok(next_row_bytes)
}

/// Compute and validate the total encoded `DataRow` body byte size and wire
/// length (`u32`) for a sequence of field byte lengths (`None` = SQL NULL,
/// `Some(0)` = empty value) without allocating any row or field buffers.
pub(crate) fn checked_output_row_total_bytes(
    field_bytes: &[Option<usize>],
    budget: PgOutputBoundsBudget,
) -> io::Result<(usize, u32)> {
    let mut row_bytes = checked_output_row_base_bytes(field_bytes.len(), budget)?;
    for &field in field_bytes {
        row_bytes = checked_output_row_add_field(row_bytes, field, budget)?;
    }
    let wire_len = checked_output_frame_wire_length(row_bytes, budget.max_output_frame_bytes)?;
    Ok((row_bytes, wire_len))
}

/// Compute and validate the exact `RowDescription` (`'T'`) body byte size
/// (`2 + sum(name_len + 19)`) and wire length (`u32`) without allocating.
pub(crate) fn checked_output_row_description_bytes(
    column_name_lens: &[usize],
    budget: PgOutputBoundsBudget,
) -> io::Result<(usize, u32)> {
    count(column_name_lens.len())?;
    let mut desc_bytes: usize = 2;
    for &name_len in column_name_lens {
        let col_bytes = name_len.checked_add(19).ok_or_else(|| {
            output_frame_bound_error("PostgreSQL RowDescription frame length overflow")
        })?;
        desc_bytes = desc_bytes.checked_add(col_bytes).ok_or_else(|| {
            output_frame_bound_error("PostgreSQL RowDescription frame length overflow")
        })?;
    }
    let wire_len = checked_output_frame_wire_length(desc_bytes, budget.max_output_frame_bytes)?;
    Ok((desc_bytes, wire_len))
}

fn known_encoded_field_len(
    value: &Value,
    oid: u32,
    binary: bool,
    budget: PgOutputBoundsBudget,
) -> io::Result<Option<usize>> {
    match value {
        Value::Null | Value::Signed(_) | Value::Unsigned(_) | Value::Float(_) => Ok(None),
        Value::Bytes(bytes) if oid == 17 => {
            if binary {
                Ok(Some(bytes.len()))
            } else {
                checked_output_bytea_text_field_length(bytes.len(), budget.max_output_field_bytes)
                    .map(|(len, _)| Some(len))
            }
        }
        Value::Bytes(_) => Ok(None),
        Value::Text(text) if oid == 17 => {
            if binary {
                Ok(Some(text.len()))
            } else {
                checked_output_bytea_text_field_length(text.len(), budget.max_output_field_bytes)
                    .map(|(len, _)| Some(len))
            }
        }
        Value::Text(text) if matches!(oid, 19 | 25 | 114 | 194 | 705 | 1042 | 1043) => {
            Ok(Some(text.len()))
        }
        Value::Text(_) => Ok(None),
    }
}

/// Logical byte footprint of a single canonical `Value` cell (struct + heap payload).
pub(crate) fn value_memory_bytes(value: &Value) -> usize {
    let heap = match value {
        Value::Null | Value::Signed(_) | Value::Unsigned(_) | Value::Float(_) => 0,
        Value::Bytes(bytes) => bytes.len(),
        Value::Text(text) => text.len(),
    };
    std::mem::size_of::<Value>().saturating_add(heap)
}

/// Logical byte footprint of materialized source rows (`QueryResult.rows`).
pub(crate) fn source_rows_memory_bytes(rows: &[Vec<Value>]) -> usize {
    let outer = rows.len().saturating_mul(std::mem::size_of::<Vec<Value>>());
    let cells = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(value_memory_bytes)
                .fold(0usize, usize::saturating_add)
        })
        .fold(0usize, usize::saturating_add);
    outer.saturating_add(cells)
}

/// Wire-frame byte size of a single PostgreSQL backend message `(tag, body)`
/// (1-byte tag + 4-byte length + body payload).
pub(crate) fn encoded_message_wire_bytes(body: &[u8]) -> usize {
    body.len().saturating_add(5)
}

/// Logical wire-frame byte footprint of an encoded PostgreSQL message batch.
pub(crate) fn encoded_messages_memory_bytes(messages: &[(u8, Vec<u8>)]) -> usize {
    messages
        .iter()
        .map(|(_, body)| encoded_message_wire_bytes(body))
        .fold(0usize, usize::saturating_add)
}

/// Point-in-time snapshot of server-wide PostgreSQL result materialization,
/// encoding, slice duplication, portal caching, and pending-send accounting.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgResultMaterializationSnapshot {
    pub(crate) active_queries: usize,
    pub(crate) peak_active_queries: usize,
    pub(crate) active_materializing_scans: usize,
    pub(crate) peak_materializing_scans: usize,
    pub(crate) total_materializing_scans_started: u64,
    pub(crate) total_materializing_scans_closed: u64,
    pub(crate) total_materializing_scans_interrupted: u64,
    pub(crate) active_source_rows_bytes: usize,
    pub(crate) peak_source_rows_bytes: usize,
    pub(crate) active_encoded_messages_bytes: usize,
    pub(crate) peak_encoded_messages_bytes: usize,
    pub(crate) active_copied_slice_bytes: usize,
    pub(crate) peak_copied_slice_bytes: usize,
    pub(crate) active_portal_cached_bytes: usize,
    pub(crate) peak_portal_cached_bytes: usize,
    pub(crate) active_pending_send_bytes: usize,
    pub(crate) peak_pending_send_bytes: usize,
    pub(crate) active_total_materialized_bytes: usize,
    pub(crate) peak_total_materialized_bytes: usize,
    pub(crate) total_queries_completed: u64,
    pub(crate) total_rows_encoded: u64,
    pub(crate) total_wire_bytes_sent: u64,
    pub(crate) total_exec_nanos: u64,
    pub(crate) total_encode_nanos: u64,
    pub(crate) total_send_nanos: u64,
    pub(crate) peak_output_field_bytes: usize,
    pub(crate) peak_output_row_bytes: usize,
    pub(crate) peak_output_frame_bytes: usize,
    pub(crate) peak_cumulative_output_bytes: usize,
    pub(crate) total_rejected_output_field_budget: u64,
    pub(crate) total_rejected_output_row_budget: u64,
    pub(crate) total_rejected_output_frame_budget: u64,
    pub(crate) total_rejected_cumulative_output_budget: u64,
    pub(crate) total_rejected_pending_send_budget: u64,
    pub(crate) total_pending_send_backpressure_flushes: u64,
    pub(crate) total_global_pending_send_waits: u64,
    pub(crate) active_writing_frames: usize,
    pub(crate) active_writing_clean_frames: usize,
    pub(crate) active_writing_partial_frames: usize,
    pub(crate) peak_active_writing_frames: usize,
    pub(crate) current_write_stall_nanos: u64,
    pub(crate) active_writing_pending_send_bytes: usize,
    pub(crate) peak_single_write_stall_nanos: u64,
    pub(crate) peak_blocked_send_pending_bytes: usize,
    pub(crate) total_blocked_send_events: u64,
    pub(crate) total_blocked_send_nanos: u64,
    pub(crate) total_send_deadline_aborts: u64,
    pub(crate) total_output_write_failures: u64,
}

/// Per-query server-side stage breakdown captured when stage recording is enabled.
#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgQueryStageSample {
    pub(crate) is_extended: bool,
    pub(crate) row_count: usize,
    pub(crate) has_binary_column: bool,
    pub(crate) exec_nanos: u64,
    pub(crate) encode_nanos: u64,
    pub(crate) send_nanos: u64,
    pub(crate) first_data_row_send_offset_nanos: Option<u64>,
    pub(crate) source_rows_bytes: usize,
    pub(crate) encoded_messages_bytes: usize,
    pub(crate) copied_slice_bytes: usize,
    pub(crate) wire_bytes_sent: usize,
    pub(crate) blocked_send_events: u64,
    pub(crate) max_frame_write_nanos: u64,
    pub(crate) peak_pending_send_bytes: usize,
    pub(crate) pending_send_backpressure_flushes: u64,
}

pub(crate) struct PgQueryCompletionRecord {
    pub(crate) is_extended: bool,
    pub(crate) row_count: usize,
    pub(crate) has_binary_column: bool,
    pub(crate) exec_duration: Duration,
    pub(crate) encode_duration: Duration,
    pub(crate) send_duration: Duration,
    pub(crate) first_data_row_send_offset_nanos: Option<u64>,
    pub(crate) source_rows_bytes: usize,
    pub(crate) encoded_messages_bytes: usize,
    pub(crate) copied_slice_bytes: usize,
    pub(crate) wire_bytes_sent: usize,
    pub(crate) blocked_send_events: u64,
    pub(crate) max_frame_write_nanos: u64,
    pub(crate) peak_pending_send_bytes: usize,
    pub(crate) pending_send_backpressure_flushes: u64,
}

struct PgActiveFrameWrite {
    id: u64,
    started: Instant,
    pending_send_bytes: usize,
    written_bytes: Arc<AtomicUsize>,
}

#[derive(Default)]
struct PgResultMaterializationState {
    active_queries: usize,
    peak_active_queries: usize,
    active_materializing_scans: usize,
    peak_materializing_scans: usize,
    total_materializing_scans_started: u64,
    total_materializing_scans_closed: u64,
    total_materializing_scans_interrupted: u64,
    active_source_rows_bytes: usize,
    peak_source_rows_bytes: usize,
    active_encoded_messages_bytes: usize,
    peak_encoded_messages_bytes: usize,
    active_copied_slice_bytes: usize,
    peak_copied_slice_bytes: usize,
    active_portal_cached_bytes: usize,
    peak_portal_cached_bytes: usize,
    active_pending_send_bytes: usize,
    peak_pending_send_bytes: usize,
    active_total_materialized_bytes: usize,
    peak_total_materialized_bytes: usize,
    total_queries_completed: u64,
    total_rows_encoded: u64,
    total_wire_bytes_sent: u64,
    total_exec_nanos: u64,
    total_encode_nanos: u64,
    total_send_nanos: u64,
    peak_output_field_bytes: usize,
    peak_output_row_bytes: usize,
    peak_output_frame_bytes: usize,
    peak_cumulative_output_bytes: usize,
    total_rejected_output_field_budget: u64,
    total_rejected_output_row_budget: u64,
    total_rejected_output_frame_budget: u64,
    total_rejected_cumulative_output_budget: u64,
    total_rejected_pending_send_budget: u64,
    total_pending_send_backpressure_flushes: u64,
    total_global_pending_send_waits: u64,
    next_write_id: u64,
    active_frame_writes: Vec<PgActiveFrameWrite>,
    peak_active_writing_frames: usize,
    peak_single_write_stall_nanos: u64,
    peak_blocked_send_pending_bytes: usize,
    total_blocked_send_events: u64,
    total_blocked_send_nanos: u64,
    total_send_deadline_aborts: u64,
    total_output_write_failures: u64,
    #[cfg(test)]
    record_stage_samples: bool,
    #[cfg(test)]
    stage_samples: Vec<PgQueryStageSample>,
}

impl PgResultMaterializationState {
    fn refresh_peaks(&mut self) {
        self.peak_active_queries = self.peak_active_queries.max(self.active_queries);
        self.peak_materializing_scans = self
            .peak_materializing_scans
            .max(self.active_materializing_scans);
        self.peak_source_rows_bytes = self
            .peak_source_rows_bytes
            .max(self.active_source_rows_bytes);
        self.peak_encoded_messages_bytes = self
            .peak_encoded_messages_bytes
            .max(self.active_encoded_messages_bytes);
        self.peak_copied_slice_bytes = self
            .peak_copied_slice_bytes
            .max(self.active_copied_slice_bytes);
        self.peak_portal_cached_bytes = self
            .peak_portal_cached_bytes
            .max(self.active_portal_cached_bytes);
        self.peak_pending_send_bytes = self
            .peak_pending_send_bytes
            .max(self.active_pending_send_bytes);
        let total = self
            .active_source_rows_bytes
            .saturating_add(self.active_encoded_messages_bytes)
            .saturating_add(self.active_copied_slice_bytes)
            .saturating_add(self.active_portal_cached_bytes)
            .saturating_add(self.active_pending_send_bytes);
        self.active_total_materialized_bytes = total;
        self.peak_total_materialized_bytes = self.peak_total_materialized_bytes.max(total);
    }
}

/// Server-scoped symmetric accountant for PostgreSQL query result materialization
/// across Simple Query (`Q`) and Extended Query (`Execute`). Tracks source rows,
/// encoded wire messages, cloned portal response slices, cached portal frames,
/// and unsent pending-send bytes without double-counting ownership transfers.
#[derive(Default)]
pub struct PgResultMaterializationTracker {
    state: Mutex<PgResultMaterializationState>,
    pending_send_cv: Condvar,
    #[cfg(test)]
    output_bounds_budget_override: Mutex<Option<PgOutputBoundsBudget>>,
    #[cfg(test)]
    cumulative_output_budget_override: Mutex<Option<PgCumulativeOutputBudget>>,
    #[cfg(test)]
    pending_send_budget_override: Mutex<Option<PgPendingSendBudget>>,
    #[cfg(test)]
    total_send_deadline_override: Mutex<Option<Duration>>,
}

enum PendingSendTransferSource {
    Encoded,
    Copied,
    Direct,
}

impl PgResultMaterializationTracker {
    pub(crate) fn output_bounds_budget(&self) -> PgOutputBoundsBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .output_bounds_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgOutputBoundsBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_output_bounds_budget_for_test(&self, budget: Option<PgOutputBoundsBudget>) {
        *self
            .output_bounds_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn cumulative_output_budget(&self) -> PgCumulativeOutputBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .cumulative_output_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgCumulativeOutputBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_cumulative_output_budget_for_test(
        &self,
        budget: Option<PgCumulativeOutputBudget>,
    ) {
        *self
            .cumulative_output_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn pending_send_budget(&self) -> PgPendingSendBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .pending_send_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgPendingSendBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_pending_send_budget_for_test(&self, budget: Option<PgPendingSendBudget>) {
        *self
            .pending_send_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn total_send_deadline(&self) -> Duration {
        #[cfg(test)]
        if let Some(deadline) = *self
            .total_send_deadline_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return deadline;
        }
        Duration::from_millis(PG_FROZEN_SLOW_READ_BUDGET_SPEC.max_total_send_deadline_ms)
    }

    #[cfg(test)]
    pub(crate) fn set_total_send_deadline_for_test(&self, deadline: Option<Duration>) {
        *self
            .total_send_deadline_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = deadline;
    }

    pub(crate) fn record_send_deadline_abort(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_send_deadline_aborts = state.total_send_deadline_aborts.saturating_add(1);
    }

    pub(crate) fn record_output_write_failure(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_output_write_failures = state.total_output_write_failures.saturating_add(1);
    }

    pub(crate) fn record_pending_send_backpressure_flush(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_pending_send_backpressure_flushes = state
            .total_pending_send_backpressure_flushes
            .saturating_add(1);
    }

    pub(crate) fn wake_pending_send_waiters(&self) {
        let _state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.pending_send_cv.notify_all();
    }

    fn wait_and_transfer_to_pending_send(
        &self,
        bytes: usize,
        budget: PgPendingSendBudget,
        source: PendingSendTransferSource,
        send_deadline: Option<Instant>,
        cancel: Option<&crate::conn::CancellationToken>,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<()> {
        let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
        if is_shutdown() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "PostgreSQL service shutting down during pending send wait",
            ));
        }
        if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
            return Err(send_cancelled_error());
        }
        if let Some(deadline) = send_deadline
            && Instant::now() >= deadline
        {
            self.record_send_deadline_abort();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
            ));
        }
        if bytes > budget.max_pending_send_bytes_per_conn {
            self.record_output_bound_rejection(PgOutputBoundKind::PendingSend);
            return Err(output_pending_send_bound_error(
                "PostgreSQL output frame exceeds per-connection pending send buffer budget",
            ));
        }
        if bytes > budget.max_global_pending_send_bytes {
            self.record_output_bound_rejection(PgOutputBoundKind::PendingSend);
            return Err(output_pending_send_bound_error(
                "PostgreSQL output frame exceeds global pending send buffer budget",
            ));
        }
        let per_write_wait_deadline = Instant::now()
            + Duration::from_millis(PG_FROZEN_SLOW_READ_BUDGET_SPEC.per_write_timeout_ms);
        let (wait_deadline, capped_by_total_deadline) = match send_deadline {
            Some(total) if total <= per_write_wait_deadline => (total, true),
            _ => (per_write_wait_deadline, false),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut waited = false;
        while state.active_pending_send_bytes.saturating_add(bytes)
            > budget.max_global_pending_send_bytes
        {
            if is_shutdown() {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "PostgreSQL service shutting down during pending send wait",
                ));
            }
            if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                return Err(send_cancelled_error());
            }
            let now = Instant::now();
            if now >= wait_deadline {
                if capped_by_total_deadline {
                    state.total_send_deadline_aborts =
                        state.total_send_deadline_aborts.saturating_add(1);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                    ));
                }
                state.total_rejected_pending_send_budget =
                    state.total_rejected_pending_send_budget.saturating_add(1);
                return Err(output_pending_send_bound_error(
                    "PostgreSQL global pending send buffer exceeds maximum byte budget",
                ));
            }
            waited = true;
            let remaining = wait_deadline.saturating_duration_since(now);
            let wait_slice = remaining.min(Duration::from_millis(50));
            let (next_state, _) = self
                .pending_send_cv
                .wait_timeout(state, wait_slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next_state;
        }
        if is_shutdown() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "PostgreSQL service shutting down during pending send wait",
            ));
        }
        if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
            return Err(send_cancelled_error());
        }
        if waited {
            state.total_global_pending_send_waits =
                state.total_global_pending_send_waits.saturating_add(1);
        }
        match source {
            PendingSendTransferSource::Encoded => {
                state.active_encoded_messages_bytes =
                    state.active_encoded_messages_bytes.saturating_sub(bytes);
            }
            PendingSendTransferSource::Copied => {
                state.active_copied_slice_bytes =
                    state.active_copied_slice_bytes.saturating_sub(bytes);
            }
            PendingSendTransferSource::Direct => {}
        }
        state.active_pending_send_bytes = state.active_pending_send_bytes.saturating_add(bytes);
        state.refresh_peaks();
        Ok(())
    }

    pub(crate) fn record_output_bounds_sample(
        &self,
        peak_field_bytes: usize,
        peak_row_bytes: usize,
        peak_frame_bytes: usize,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_output_field_bytes = state.peak_output_field_bytes.max(peak_field_bytes);
        state.peak_output_row_bytes = state.peak_output_row_bytes.max(peak_row_bytes);
        state.peak_output_frame_bytes = state.peak_output_frame_bytes.max(peak_frame_bytes);
    }

    pub(crate) fn record_cumulative_output_sample(&self, cumulative_bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_cumulative_output_bytes =
            state.peak_cumulative_output_bytes.max(cumulative_bytes);
    }

    pub(crate) fn record_output_bound_rejection(&self, kind: PgOutputBoundKind) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match kind {
            PgOutputBoundKind::Field => {
                state.total_rejected_output_field_budget =
                    state.total_rejected_output_field_budget.saturating_add(1);
            }
            PgOutputBoundKind::Row => {
                state.total_rejected_output_row_budget =
                    state.total_rejected_output_row_budget.saturating_add(1);
            }
            PgOutputBoundKind::Frame => {
                state.total_rejected_output_frame_budget =
                    state.total_rejected_output_frame_budget.saturating_add(1);
            }
            PgOutputBoundKind::Cumulative => {
                state.total_rejected_cumulative_output_budget = state
                    .total_rejected_cumulative_output_budget
                    .saturating_add(1);
            }
            PgOutputBoundKind::PendingSend => {
                state.total_rejected_pending_send_budget =
                    state.total_rejected_pending_send_budget.saturating_add(1);
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> PgResultMaterializationSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let active_writing_frames = state.active_frame_writes.len();
        let active_writing_partial_frames = state
            .active_frame_writes
            .iter()
            .filter(|entry| entry.written_bytes.load(Ordering::Acquire) > 0)
            .count();
        let active_writing_clean_frames =
            active_writing_frames.saturating_sub(active_writing_partial_frames);
        let current_write_stall_nanos = state
            .active_frame_writes
            .iter()
            .map(|entry| {
                now.saturating_duration_since(entry.started)
                    .as_nanos()
                    .min(u64::MAX as u128) as u64
            })
            .max()
            .unwrap_or(0);
        let active_writing_pending_send_bytes = state
            .active_frame_writes
            .iter()
            .map(|entry| entry.pending_send_bytes)
            .fold(0usize, usize::saturating_add);
        let blocked_threshold_nanos = u128::from(
            PG_FROZEN_SLOW_READ_BUDGET_SPEC
                .blocked_send_observation_threshold_ms
                .saturating_mul(1_000_000),
        );
        let live_blocked_pending = state
            .active_frame_writes
            .iter()
            .filter(|entry| {
                now.saturating_duration_since(entry.started).as_nanos() >= blocked_threshold_nanos
            })
            .map(|entry| entry.pending_send_bytes)
            .fold(0usize, usize::saturating_add);
        PgResultMaterializationSnapshot {
            active_queries: state.active_queries,
            peak_active_queries: state.peak_active_queries,
            active_materializing_scans: state.active_materializing_scans,
            peak_materializing_scans: state.peak_materializing_scans,
            total_materializing_scans_started: state.total_materializing_scans_started,
            total_materializing_scans_closed: state.total_materializing_scans_closed,
            total_materializing_scans_interrupted: state.total_materializing_scans_interrupted,
            active_source_rows_bytes: state.active_source_rows_bytes,
            peak_source_rows_bytes: state.peak_source_rows_bytes,
            active_encoded_messages_bytes: state.active_encoded_messages_bytes,
            peak_encoded_messages_bytes: state.peak_encoded_messages_bytes,
            active_copied_slice_bytes: state.active_copied_slice_bytes,
            peak_copied_slice_bytes: state.peak_copied_slice_bytes,
            active_portal_cached_bytes: state.active_portal_cached_bytes,
            peak_portal_cached_bytes: state.peak_portal_cached_bytes,
            active_pending_send_bytes: state.active_pending_send_bytes,
            peak_pending_send_bytes: state.peak_pending_send_bytes,
            active_total_materialized_bytes: state.active_total_materialized_bytes,
            peak_total_materialized_bytes: state.peak_total_materialized_bytes,
            total_queries_completed: state.total_queries_completed,
            total_rows_encoded: state.total_rows_encoded,
            total_wire_bytes_sent: state.total_wire_bytes_sent,
            total_exec_nanos: state.total_exec_nanos,
            total_encode_nanos: state.total_encode_nanos,
            total_send_nanos: state.total_send_nanos,
            peak_output_field_bytes: state.peak_output_field_bytes,
            peak_output_row_bytes: state.peak_output_row_bytes,
            peak_output_frame_bytes: state.peak_output_frame_bytes,
            peak_cumulative_output_bytes: state.peak_cumulative_output_bytes,
            total_rejected_output_field_budget: state.total_rejected_output_field_budget,
            total_rejected_output_row_budget: state.total_rejected_output_row_budget,
            total_rejected_output_frame_budget: state.total_rejected_output_frame_budget,
            total_rejected_cumulative_output_budget: state.total_rejected_cumulative_output_budget,
            total_rejected_pending_send_budget: state.total_rejected_pending_send_budget,
            total_pending_send_backpressure_flushes: state.total_pending_send_backpressure_flushes,
            total_global_pending_send_waits: state.total_global_pending_send_waits,
            active_writing_frames,
            active_writing_clean_frames,
            active_writing_partial_frames,
            peak_active_writing_frames: state
                .peak_active_writing_frames
                .max(active_writing_frames),
            current_write_stall_nanos,
            active_writing_pending_send_bytes,
            peak_single_write_stall_nanos: state
                .peak_single_write_stall_nanos
                .max(current_write_stall_nanos),
            peak_blocked_send_pending_bytes: state
                .peak_blocked_send_pending_bytes
                .max(live_blocked_pending),
            total_blocked_send_events: state.total_blocked_send_events,
            total_blocked_send_nanos: state.total_blocked_send_nanos,
            total_send_deadline_aborts: state.total_send_deadline_aborts,
            total_output_write_failures: state.total_output_write_failures,
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_peaks_for_test(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_active_queries = state.active_queries;
        state.peak_materializing_scans = state.active_materializing_scans;
        state.total_materializing_scans_started = 0;
        state.total_materializing_scans_closed = 0;
        state.total_materializing_scans_interrupted = 0;
        state.peak_source_rows_bytes = state.active_source_rows_bytes;
        state.peak_encoded_messages_bytes = state.active_encoded_messages_bytes;
        state.peak_copied_slice_bytes = state.active_copied_slice_bytes;
        state.peak_portal_cached_bytes = state.active_portal_cached_bytes;
        state.peak_pending_send_bytes = state.active_pending_send_bytes;
        state.peak_total_materialized_bytes = state.active_total_materialized_bytes;
        state.total_queries_completed = 0;
        state.total_rows_encoded = 0;
        state.total_wire_bytes_sent = 0;
        state.total_exec_nanos = 0;
        state.total_encode_nanos = 0;
        state.total_send_nanos = 0;
        state.peak_output_field_bytes = 0;
        state.peak_output_row_bytes = 0;
        state.peak_output_frame_bytes = 0;
        state.peak_cumulative_output_bytes = 0;
        state.total_rejected_output_field_budget = 0;
        state.total_rejected_output_row_budget = 0;
        state.total_rejected_output_frame_budget = 0;
        state.total_rejected_cumulative_output_budget = 0;
        state.total_rejected_pending_send_budget = 0;
        state.total_pending_send_backpressure_flushes = 0;
        state.total_global_pending_send_waits = 0;
        state.peak_active_writing_frames = state.active_frame_writes.len();
        state.peak_single_write_stall_nanos = 0;
        state.peak_blocked_send_pending_bytes = 0;
        state.total_blocked_send_events = 0;
        state.total_blocked_send_nanos = 0;
        state.total_send_deadline_aborts = 0;
        state.total_output_write_failures = 0;
        state.stage_samples.clear();
    }

    #[cfg(test)]
    pub(crate) fn set_record_stage_samples_for_test(&self, enabled: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.record_stage_samples = enabled;
        if !enabled {
            state.stage_samples.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn take_stage_samples_for_test(&self) -> Vec<PgQueryStageSample> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut state.stage_samples)
    }

    pub(crate) fn begin_query(self: &Arc<Self>) -> PgActiveQueryGuard {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_queries = state.active_queries.saturating_add(1);
            state.refresh_peaks();
        }
        PgActiveQueryGuard {
            tracker: Arc::clone(self),
        }
    }

    pub(crate) fn begin_materializing_scan(self: &Arc<Self>) -> PgMaterializingScanGuard {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_materializing_scans = state.active_materializing_scans.saturating_add(1);
            state.total_materializing_scans_started =
                state.total_materializing_scans_started.saturating_add(1);
            state.refresh_peaks();
        }
        PgMaterializingScanGuard {
            tracker: Arc::clone(self),
            interrupted: false,
        }
    }

    pub(crate) fn track_source_rows(self: &Arc<Self>, bytes: usize) -> PgSourceRowsGuard {
        if bytes > 0 {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_source_rows_bytes = state.active_source_rows_bytes.saturating_add(bytes);
            state.refresh_peaks();
        }
        PgSourceRowsGuard {
            tracker: Arc::clone(self),
            bytes,
        }
    }

    pub(crate) fn track_encoded_messages(
        self: &Arc<Self>,
        bytes: usize,
    ) -> PgEncodedMessagesGuard {
        if bytes > 0 {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_encoded_messages_bytes =
                state.active_encoded_messages_bytes.saturating_add(bytes);
            state.refresh_peaks();
        }
        PgEncodedMessagesGuard {
            tracker: Arc::clone(self),
            bytes,
        }
    }

    pub(crate) fn track_copied_slice(self: &Arc<Self>, bytes: usize) -> PgCopiedSliceGuard {
        if bytes > 0 {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_copied_slice_bytes = state.active_copied_slice_bytes.saturating_add(bytes);
            state.refresh_peaks();
        }
        PgCopiedSliceGuard {
            tracker: Arc::clone(self),
            bytes,
        }
    }

    pub(crate) fn apply_portal_cached_delta(&self, previous: usize, current: usize) {
        if previous == current {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_portal_cached_bytes = state
            .active_portal_cached_bytes
            .saturating_sub(previous)
            .saturating_add(current);
        state.refresh_peaks();
    }

    pub(crate) fn begin_frame_write(
        self: &Arc<Self>,
        pending_send_bytes: usize,
    ) -> PgFrameWriteGuard {
        let started = Instant::now();
        let written_bytes = Arc::new(AtomicUsize::new(0));
        let id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = state.next_write_id;
            state.next_write_id = state.next_write_id.wrapping_add(1);
            state.active_frame_writes.push(PgActiveFrameWrite {
                id,
                started,
                pending_send_bytes,
                written_bytes: Arc::clone(&written_bytes),
            });
            state.peak_active_writing_frames = state
                .peak_active_writing_frames
                .max(state.active_frame_writes.len());
            id
        };
        PgFrameWriteGuard {
            tracker: Arc::clone(self),
            id,
            started,
            pending_send_bytes,
            written_bytes,
            finished: false,
        }
    }

    pub(crate) fn record_completion(&self, record: PgQueryCompletionRecord) {
        let exec_nanos = record.exec_duration.as_nanos().min(u64::MAX as u128) as u64;
        let encode_nanos = record.encode_duration.as_nanos().min(u64::MAX as u128) as u64;
        let send_nanos = record.send_duration.as_nanos().min(u64::MAX as u128) as u64;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_queries_completed = state.total_queries_completed.saturating_add(1);
        state.total_rows_encoded = state
            .total_rows_encoded
            .saturating_add(record.row_count as u64);
        state.total_wire_bytes_sent = state
            .total_wire_bytes_sent
            .saturating_add(record.wire_bytes_sent as u64);
        state.total_exec_nanos = state.total_exec_nanos.saturating_add(exec_nanos);
        state.total_encode_nanos = state.total_encode_nanos.saturating_add(encode_nanos);
        state.total_send_nanos = state.total_send_nanos.saturating_add(send_nanos);
        #[cfg(test)]
        if state.record_stage_samples {
            state.stage_samples.push(PgQueryStageSample {
                is_extended: record.is_extended,
                row_count: record.row_count,
                has_binary_column: record.has_binary_column,
                exec_nanos,
                encode_nanos,
                send_nanos,
                first_data_row_send_offset_nanos: record.first_data_row_send_offset_nanos,
                source_rows_bytes: record.source_rows_bytes,
                encoded_messages_bytes: record.encoded_messages_bytes,
                copied_slice_bytes: record.copied_slice_bytes,
                wire_bytes_sent: record.wire_bytes_sent,
                blocked_send_events: record.blocked_send_events,
                max_frame_write_nanos: record.max_frame_write_nanos,
                peak_pending_send_bytes: record.peak_pending_send_bytes,
                pending_send_backpressure_flushes: record.pending_send_backpressure_flushes,
            });
        }
    }
}

pub(crate) struct PgFrameWriteGuard {
    tracker: Arc<PgResultMaterializationTracker>,
    id: u64,
    started: Instant,
    pending_send_bytes: usize,
    written_bytes: Arc<AtomicUsize>,
    finished: bool,
}

impl PgFrameWriteGuard {
    pub(crate) fn record_written(&self, bytes: usize) {
        self.written_bytes.store(bytes, Ordering::Release);
    }

    fn record_finish(&mut self) -> (u64, bool) {
        if self.finished {
            return (0, false);
        }
        self.finished = true;
        let elapsed_nanos = self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let threshold_nanos = PG_FROZEN_SLOW_READ_BUDGET_SPEC
            .blocked_send_observation_threshold_ms
            .saturating_mul(1_000_000);
        let was_blocked = elapsed_nanos >= threshold_nanos;
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = state
            .active_frame_writes
            .iter()
            .position(|entry| entry.id == self.id)
        {
            state.active_frame_writes.swap_remove(pos);
        }
        state.peak_single_write_stall_nanos =
            state.peak_single_write_stall_nanos.max(elapsed_nanos);
        if was_blocked {
            state.total_blocked_send_events = state.total_blocked_send_events.saturating_add(1);
            state.total_blocked_send_nanos =
                state.total_blocked_send_nanos.saturating_add(elapsed_nanos);
            state.peak_blocked_send_pending_bytes = state
                .peak_blocked_send_pending_bytes
                .max(self.pending_send_bytes);
        }
        (elapsed_nanos, was_blocked)
    }

    pub(crate) fn finish(mut self) -> (u64, bool) {
        self.record_finish()
    }
}

impl Drop for PgFrameWriteGuard {
    fn drop(&mut self) {
        let _ = self.record_finish();
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PgResponseSendBlockMode {
    /// Pause inside `write_observed_frame` at a clean complete-frame boundary
    /// with 0 bytes of the target frame written (after flushing prior frames).
    CleanBoundary,
    /// Write `prefix_bytes` (`1..total_len`) of the target frame to the real
    /// socket, flush it, and pause mid-frame (half-frame boundary).
    PartialFrame { prefix_bytes: usize },
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PgResponseSendBlockEvent {
    pub(crate) tag: u8,
    pub(crate) is_extended: bool,
    pub(crate) written_bytes: usize,
    pub(crate) frame_wire_bytes: usize,
}

#[cfg(test)]
enum ResponseSendBlockOutcome {
    CancelledClean,
    CancelledPartial,
    PeerDisconnected,
    Shutdown,
    DeadlineExceeded,
}

#[cfg(test)]
struct PgResponseSendBlockState {
    target_tag: u8,
    skip_matching_frames: u64,
    target_is_extended: Option<bool>,
    mode: PgResponseSendBlockMode,
    entered: std::sync::mpsc::SyncSender<PgResponseSendBlockEvent>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static PG_RESPONSE_SEND_BLOCK: Mutex<Option<PgResponseSendBlockState>> = Mutex::new(None);

#[cfg(test)]
pub(crate) struct PgResponseSendBlockGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for PgResponseSendBlockGuard {
    fn drop(&mut self) {
        let mut slot = PG_RESPONSE_SEND_BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
}

/// Install a deterministic one-shot blocked-send boundary barrier inside
/// `PgPendingSendGuard::write_observed_frame`. Wakes promptly on shutdown,
/// `CancellationToken`, peer disconnect, total send deadline, or manual
/// release without mocking SQL execution, results, or transactions.
#[cfg(test)]
pub(crate) fn install_response_send_block(
    target_tag: u8,
    skip_matching_frames: u64,
    target_is_extended: Option<bool>,
    mode: PgResponseSendBlockMode,
) -> (
    PgResponseSendBlockGuard,
    std::sync::mpsc::Receiver<PgResponseSendBlockEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = PG_RESPONSE_SEND_BLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(PgResponseSendBlockState {
        target_tag,
        skip_matching_frames,
        target_is_extended,
        mode,
        entered: entered_tx,
        release: release_rx,
    });
    (
        PgResponseSendBlockGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn maybe_block_response_send_write(
    socket: &mut crate::pg_transport::PgTransport,
    tag: u8,
    header: &[u8; 5],
    body: &[u8],
    written: &mut usize,
    write_guard: &PgFrameWriteGuard,
    is_extended: bool,
    cancel: Option<&crate::conn::CancellationToken>,
    shutdown: Option<&AtomicBool>,
    send_deadline: Option<Instant>,
) -> io::Result<Option<ResponseSendBlockOutcome>> {
    let pending = {
        let mut slot = PG_RESPONSE_SEND_BLOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fire = if let Some(state) = slot.as_mut() {
            if state.target_tag != tag
                || state
                    .target_is_extended
                    .is_some_and(|expected| expected != is_extended)
            {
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

    let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
    let is_tls = socket.tls_state().is_some();
    let total_len = header.len().saturating_add(body.len());

    match state.mode {
        PgResponseSendBlockMode::PartialFrame { prefix_bytes } => {
            let prefix = prefix_bytes.clamp(1, total_len.saturating_sub(1).max(1));
            let header_part = prefix.min(header.len());
            let write_res = socket.write_all(&header[..header_part]).and_then(|()| {
                if prefix > header.len() {
                    socket.write_all(&body[..(prefix - header.len())])?;
                }
                socket.flush()
            });
            if let Err(err) = write_res {
                socket.mark_framing_broken();
                if is_shutdown() {
                    return Ok(Some(ResponseSendBlockOutcome::Shutdown));
                }
                return Err(err);
            }
            *written = prefix;
            write_guard.record_written(prefix);
        }
        PgResponseSendBlockMode::CleanBoundary => {
            if let Err(err) = socket.flush() {
                socket.mark_framing_broken();
                if is_shutdown() {
                    return Ok(Some(ResponseSendBlockOutcome::Shutdown));
                }
                return Err(err);
            }
        }
    }

    let _ = state.entered.send(PgResponseSendBlockEvent {
        tag,
        is_extended,
        written_bytes: *written,
        frame_wire_bytes: total_len,
    });

    loop {
        if is_shutdown() {
            return Ok(Some(ResponseSendBlockOutcome::Shutdown));
        }
        if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
            if *written == 0 && !is_tls {
                return Ok(Some(ResponseSendBlockOutcome::CancelledClean));
            }
            return Ok(Some(ResponseSendBlockOutcome::CancelledPartial));
        }
        if !socket.is_peer_alive() {
            return Ok(Some(ResponseSendBlockOutcome::PeerDisconnected));
        }
        if let Some(deadline) = send_deadline
            && Instant::now() >= deadline
        {
            return Ok(Some(ResponseSendBlockOutcome::DeadlineExceeded));
        }
        match state.release.recv_timeout(Duration::from_millis(5)) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PgAfterDataRowBarrierEvent {
    pub(crate) is_extended: bool,
    pub(crate) emitted_data_rows: usize,
    pub(crate) wire_bytes_sent: usize,
    pub(crate) remaining_pending_send_bytes: usize,
    pub(crate) cancel_token_addr: Option<usize>,
}

#[cfg(test)]
struct PgAfterDataRowBarrierState {
    target_data_row_count: usize,
    target_is_extended: Option<bool>,
    wake_on_cancel: bool,
    wake_on_disconnect: bool,
    entered: std::sync::mpsc::SyncSender<PgAfterDataRowBarrierEvent>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static PG_AFTER_DATA_ROW_BARRIER: Mutex<Option<PgAfterDataRowBarrierState>> = Mutex::new(None);

#[cfg(test)]
pub(crate) struct PgAfterDataRowBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for PgAfterDataRowBarrierGuard {
    fn drop(&mut self) {
        let mut slot = PG_AFTER_DATA_ROW_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
}

/// Install a deterministic one-shot barrier immediately after writing and
/// flushing the `target_data_row_count`-th complete `DataRow` (`'D'`) wire
/// frame (1-indexed). Reused by Task 27 (post-complete-row measurement) and
/// Task 31 (post-complete-row cancel/disconnect).
#[cfg(test)]
pub(crate) fn install_after_data_row_barrier(
    target_data_row_count: usize,
    target_is_extended: Option<bool>,
) -> (
    PgAfterDataRowBarrierGuard,
    std::sync::mpsc::Receiver<PgAfterDataRowBarrierEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    install_after_data_row_barrier_with_wake(
        target_data_row_count,
        target_is_extended,
        false,
        false,
    )
}

/// Like `install_after_data_row_barrier`, with optional automatic wake when
/// the response's `CancellationToken` is cancelled or when the TCP peer
/// disconnects (EOF / half-close / RST).
#[cfg(test)]
pub(crate) fn install_after_data_row_barrier_with_wake(
    target_data_row_count: usize,
    target_is_extended: Option<bool>,
    wake_on_cancel: bool,
    wake_on_disconnect: bool,
) -> (
    PgAfterDataRowBarrierGuard,
    std::sync::mpsc::Receiver<PgAfterDataRowBarrierEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = PG_AFTER_DATA_ROW_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(PgAfterDataRowBarrierState {
        target_data_row_count: target_data_row_count.max(1),
        target_is_extended,
        wake_on_cancel,
        wake_on_disconnect,
        entered: entered_tx,
        release: release_rx,
    });
    (
        PgAfterDataRowBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
fn maybe_pause_after_data_row_barrier(
    socket: &crate::pg_transport::PgTransport,
    is_extended: bool,
    emitted_data_rows: usize,
    wire_bytes_sent: usize,
    remaining_pending_send_bytes: usize,
    cancel: Option<&crate::conn::CancellationToken>,
) {
    let pending = {
        let mut slot = PG_AFTER_DATA_ROW_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.target_data_row_count == emitted_data_rows
                && state
                    .target_is_extended
                    .is_none_or(|expected| expected == is_extended)
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let _ = state.entered.send(PgAfterDataRowBarrierEvent {
            is_extended,
            emitted_data_rows,
            wire_bytes_sent,
            remaining_pending_send_bytes,
            cancel_token_addr: cancel
                .map(|token| token as *const crate::conn::CancellationToken as usize),
        });
        loop {
            if state.wake_on_cancel
                && cancel.is_some_and(crate::conn::CancellationToken::is_cancelled)
            {
                break;
            }
            if state.wake_on_disconnect && !socket.is_peer_alive() {
                break;
            }
            match state.release.recv_timeout(Duration::from_millis(5)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

pub(crate) struct PgActiveQueryGuard {
    tracker: Arc<PgResultMaterializationTracker>,
}

impl Drop for PgActiveQueryGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_queries = state.active_queries.saturating_sub(1);
        state.refresh_peaks();
    }
}

pub(crate) struct PgMaterializingScanGuard {
    tracker: Arc<PgResultMaterializationTracker>,
    interrupted: bool,
}

impl PgMaterializingScanGuard {
    pub(crate) fn mark_interrupted(&mut self) {
        self.interrupted = true;
    }
}

impl Drop for PgMaterializingScanGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_materializing_scans = state.active_materializing_scans.saturating_sub(1);
        state.total_materializing_scans_closed =
            state.total_materializing_scans_closed.saturating_add(1);
        if self.interrupted {
            state.total_materializing_scans_interrupted =
                state.total_materializing_scans_interrupted.saturating_add(1);
        }
        state.refresh_peaks();
    }
}

pub(crate) struct PgSourceRowsGuard {
    tracker: Arc<PgResultMaterializationTracker>,
    bytes: usize,
}

impl PgSourceRowsGuard {
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn add_bytes(&mut self, bytes: usize) {
        if bytes > 0 {
            self.bytes = self.bytes.saturating_add(bytes);
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_source_rows_bytes = state.active_source_rows_bytes.saturating_add(bytes);
            state.refresh_peaks();
        }
    }

    pub(crate) fn clear(&mut self) {
        let released = std::mem::take(&mut self.bytes);
        if released > 0 {
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_source_rows_bytes =
                state.active_source_rows_bytes.saturating_sub(released);
            state.refresh_peaks();
        }
    }
}

impl Drop for PgSourceRowsGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_source_rows_bytes =
                state.active_source_rows_bytes.saturating_sub(self.bytes);
            state.refresh_peaks();
        }
    }
}

pub(crate) struct PgEncodedMessagesGuard {
    tracker: Arc<PgResultMaterializationTracker>,
    bytes: usize,
}

impl PgEncodedMessagesGuard {
    pub(crate) fn new_empty(tracker: &Arc<PgResultMaterializationTracker>) -> Self {
        Self {
            tracker: Arc::clone(tracker),
            bytes: 0,
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn add_bytes(&mut self, bytes: usize) {
        if bytes > 0 {
            self.bytes = self.bytes.saturating_add(bytes);
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_encoded_messages_bytes =
                state.active_encoded_messages_bytes.saturating_add(bytes);
            state.refresh_peaks();
        }
    }

    pub(crate) fn clear(&mut self) {
        let released = std::mem::take(&mut self.bytes);
        if released > 0 {
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_encoded_messages_bytes =
                state.active_encoded_messages_bytes.saturating_sub(released);
            state.refresh_peaks();
        }
    }
}

impl Drop for PgEncodedMessagesGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_encoded_messages_bytes = state
                .active_encoded_messages_bytes
                .saturating_sub(self.bytes);
            state.refresh_peaks();
        }
    }
}

pub(crate) struct PgCopiedSliceGuard {
    tracker: Arc<PgResultMaterializationTracker>,
    bytes: usize,
}

impl Drop for PgCopiedSliceGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_copied_slice_bytes =
                state.active_copied_slice_bytes.saturating_sub(self.bytes);
            state.refresh_peaks();
        }
    }
}

pub(crate) struct PgPendingSendGuard {
    tracker: Arc<PgResultMaterializationTracker>,
    send_deadline: Option<Instant>,
    remaining_bytes: usize,
    peak_pending_send_bytes: usize,
    emitted_data_rows: usize,
    wire_bytes_sent: usize,
    blocked_send_events: u64,
    max_frame_write_nanos: u64,
    backpressure_flushes: u64,
}

impl PgPendingSendGuard {
    #[allow(dead_code)]
    pub(crate) fn new_empty(tracker: &Arc<PgResultMaterializationTracker>) -> Self {
        Self {
            tracker: Arc::clone(tracker),
            send_deadline: None,
            remaining_bytes: 0,
            peak_pending_send_bytes: 0,
            emitted_data_rows: 0,
            wire_bytes_sent: 0,
            blocked_send_events: 0,
            max_frame_write_nanos: 0,
            backpressure_flushes: 0,
        }
    }

    pub(crate) fn new_with_deadline(
        tracker: &Arc<PgResultMaterializationTracker>,
        send_deadline: Instant,
    ) -> Self {
        Self {
            tracker: Arc::clone(tracker),
            send_deadline: Some(send_deadline),
            remaining_bytes: 0,
            peak_pending_send_bytes: 0,
            emitted_data_rows: 0,
            wire_bytes_sent: 0,
            blocked_send_events: 0,
            max_frame_write_nanos: 0,
            backpressure_flushes: 0,
        }
    }

    pub(crate) fn blocked_send_events(&self) -> u64 {
        self.blocked_send_events
    }

    pub(crate) fn max_frame_write_nanos(&self) -> u64 {
        self.max_frame_write_nanos
    }

    pub(crate) fn peak_pending_send_bytes(&self) -> usize {
        self.peak_pending_send_bytes
    }

    pub(crate) fn backpressure_flushes(&self) -> u64 {
        self.backpressure_flushes
    }

    pub(crate) fn record_backpressure_flush(&mut self) {
        self.backpressure_flushes = self.backpressure_flushes.saturating_add(1);
        self.tracker.record_pending_send_backpressure_flush();
    }

    /// Atomically move `encoded_guard`'s bytes into the pending-send queue
    /// under `budget` (waiting on the tracker condvar if global pending-send
    /// bytes are currently saturated by other connections).
    pub(crate) fn load_encoded_chunk(
        &mut self,
        mut encoded_guard: PgEncodedMessagesGuard,
        budget: PgPendingSendBudget,
        cancel: Option<&crate::conn::CancellationToken>,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<()> {
        debug_assert_eq!(self.remaining_bytes, 0);
        let bytes = encoded_guard.bytes;
        if bytes == 0 {
            if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "PostgreSQL service shutting down during pending send load",
                ));
            }
            if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                return Err(send_cancelled_error());
            }
            return Ok(());
        }
        self.tracker.wait_and_transfer_to_pending_send(
            bytes,
            budget,
            PendingSendTransferSource::Encoded,
            self.send_deadline,
            cancel,
            shutdown,
        )?;
        encoded_guard.bytes = 0;
        self.remaining_bytes = bytes;
        self.peak_pending_send_bytes = self.peak_pending_send_bytes.max(bytes);
        Ok(())
    }

    /// Atomically move `bytes` from an existing `PgCopiedSliceGuard` into
    /// the pending-send queue without double-counting total materialized bytes.
    pub(crate) fn transfer_partial_from_copied(
        &mut self,
        copied_guard: &mut PgCopiedSliceGuard,
        bytes: usize,
        budget: PgPendingSendBudget,
        cancel: Option<&crate::conn::CancellationToken>,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<()> {
        debug_assert_eq!(self.remaining_bytes, 0);
        let transfer = bytes.min(copied_guard.bytes);
        if transfer == 0 {
            if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "PostgreSQL service shutting down during pending send load",
                ));
            }
            if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                return Err(send_cancelled_error());
            }
            return Ok(());
        }
        self.tracker.wait_and_transfer_to_pending_send(
            transfer,
            budget,
            PendingSendTransferSource::Copied,
            self.send_deadline,
            cancel,
            shutdown,
        )?;
        copied_guard.bytes -= transfer;
        self.remaining_bytes = transfer;
        self.peak_pending_send_bytes = self.peak_pending_send_bytes.max(transfer);
        Ok(())
    }

    /// Reserve `bytes` directly in the pending-send queue for zero-copy
    /// bounded chunk streaming from an already-accounted source (e.g. cached
    /// `portal.messages`).
    pub(crate) fn load_direct_chunk(
        &mut self,
        bytes: usize,
        budget: PgPendingSendBudget,
        cancel: Option<&crate::conn::CancellationToken>,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<()> {
        debug_assert_eq!(self.remaining_bytes, 0);
        if bytes == 0 {
            if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "PostgreSQL service shutting down during pending send load",
                ));
            }
            if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                return Err(send_cancelled_error());
            }
            return Ok(());
        }
        self.tracker.wait_and_transfer_to_pending_send(
            bytes,
            budget,
            PendingSendTransferSource::Direct,
            self.send_deadline,
            cancel,
            shutdown,
        )?;
        self.remaining_bytes = bytes;
        self.peak_pending_send_bytes = self.peak_pending_send_bytes.max(bytes);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_observed_frame(
        &mut self,
        socket: &mut crate::pg_transport::PgTransport,
        tag: u8,
        body: &[u8],
        max_output_frame_bytes: usize,
        is_extended: bool,
        cancel: Option<&crate::conn::CancellationToken>,
        shutdown: Option<&AtomicBool>,
    ) -> io::Result<usize> {
        let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
        if is_shutdown() {
            socket.mark_framing_broken();
            self.tracker.record_output_write_failure();
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "PostgreSQL service shutting down during response send",
            ));
        }
        if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
            return Err(send_cancelled_error());
        }
        if !socket.is_peer_alive() {
            socket.mark_framing_broken();
            self.tracker.record_output_write_failure();
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer disconnected during PostgreSQL response send",
            ));
        }
        if let Some(deadline) = self.send_deadline
            && Instant::now() >= deadline
        {
            self.tracker.record_send_deadline_abort();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
            ));
        }
        let wire_len = checked_output_frame_wire_length(body.len(), max_output_frame_bytes)?;
        let mut header = [tag; 5];
        header[1..].copy_from_slice(&wire_len.to_be_bytes());
        let frame_bytes = encoded_message_wire_bytes(body);
        let total_len = header.len().saturating_add(body.len());
        let is_tls = socket.tls_state().is_some();

        let write_guard = self.tracker.begin_frame_write(self.remaining_bytes);
        let write_result: io::Result<()> = (|| {
            #[cfg(test)]
            crate::pg_conn::maybe_inject_output_write_fault(socket, tag, &header, body)?;

            let mut written: usize = 0;
            let mut write_attempted = false;

            #[cfg(test)]
            if let Some(outcome) = maybe_block_response_send_write(
                socket,
                tag,
                &header,
                body,
                &mut written,
                &write_guard,
                is_extended,
                cancel,
                shutdown,
                self.send_deadline,
            )? {
                match outcome {
                    ResponseSendBlockOutcome::CancelledClean => return Err(send_cancelled_error()),
                    ResponseSendBlockOutcome::CancelledPartial => {
                        socket.mark_framing_broken();
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "PostgreSQL response send cancelled mid-frame",
                        ));
                    }
                    ResponseSendBlockOutcome::PeerDisconnected => {
                        socket.mark_framing_broken();
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer disconnected during blocked PostgreSQL response send",
                        ));
                    }
                    ResponseSendBlockOutcome::Shutdown => {
                        socket.mark_framing_broken();
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "PostgreSQL service shutting down during blocked response send",
                        ));
                    }
                    ResponseSendBlockOutcome::DeadlineExceeded => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                        ));
                    }
                }
            }

            let mut slice_guard = crate::pg_transport::PgWriteSliceGuard::enter(
                socket,
                crate::pg_transport::PG_RESPONSE_WRITE_CANCEL_SLICE,
            )?;

            while written < total_len {
                if is_shutdown() {
                    slice_guard.transport().mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "PostgreSQL service shutting down during response send",
                    ));
                }
                if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                    if written == 0 && (!is_tls || !write_attempted) {
                        return Err(send_cancelled_error());
                    }
                    slice_guard.transport().mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "PostgreSQL response send cancelled mid-frame",
                    ));
                }
                if !slice_guard.transport().is_peer_alive() {
                    slice_guard.transport().mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "peer disconnected during PostgreSQL response send",
                    ));
                }
                if let Some(deadline) = self.send_deadline
                    && Instant::now() >= deadline
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                    ));
                }

                write_attempted = true;
                let slice_res = if written < header.len() {
                    let bufs = [IoSlice::new(&header[written..]), IoSlice::new(body)];
                    slice_guard.transport().write_vectored(&bufs)
                } else {
                    slice_guard
                        .transport()
                        .write(&body[written - header.len()..])
                };
                match slice_res {
                    Ok(0) => {
                        slice_guard.transport().mark_framing_broken();
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write PostgreSQL response frame",
                        ));
                    }
                    Ok(n) => {
                        written = written.saturating_add(n);
                        write_guard.record_written(written);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        if is_shutdown() {
                            slice_guard.transport().mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionAborted,
                                "PostgreSQL service shutting down during blocked response send",
                            ));
                        }
                        if crate::pg_transport::is_total_send_deadline_error(&error)
                            || self
                                .send_deadline
                                .is_some_and(|deadline| Instant::now() >= deadline)
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                            ));
                        }
                        if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                            if written == 0 && !is_tls {
                                return Err(send_cancelled_error());
                            }
                            slice_guard.transport().mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "PostgreSQL response send cancelled mid-frame",
                            ));
                        }
                        if !slice_guard.transport().is_peer_alive() {
                            slice_guard.transport().mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "peer disconnected during blocked PostgreSQL response send",
                            ));
                        }
                        continue;
                    }
                    Err(error) => {
                        slice_guard.transport().mark_framing_broken();
                        return Err(error);
                    }
                }
            }

            loop {
                if is_shutdown() {
                    slice_guard.transport().mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "PostgreSQL service shutting down during response flush",
                    ));
                }
                match slice_guard.transport().flush() {
                    Ok(()) => return Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        if is_shutdown() {
                            slice_guard.transport().mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionAborted,
                                "PostgreSQL service shutting down during response flush",
                            ));
                        }
                        if crate::pg_transport::is_total_send_deadline_error(&error)
                            || self
                                .send_deadline
                                .is_some_and(|deadline| Instant::now() >= deadline)
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                            ));
                        }
                        if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                            slice_guard.transport().mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "PostgreSQL response flush cancelled mid-frame",
                            ));
                        }
                        if !slice_guard.transport().is_peer_alive() {
                            slice_guard.transport().mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "peer disconnected during PostgreSQL response flush",
                            ));
                        }
                        continue;
                    }
                    Err(error) => {
                        slice_guard.transport().mark_framing_broken();
                        return Err(error);
                    }
                }
            }
        })();
        let (elapsed_nanos, was_blocked) = write_guard.finish();
        self.max_frame_write_nanos = self.max_frame_write_nanos.max(elapsed_nanos);
        if was_blocked {
            self.blocked_send_events = self.blocked_send_events.saturating_add(1);
        }
        if let Err(error) = write_result {
            if is_send_cancelled_error(&error) {
                return Err(error);
            }
            if crate::pg_transport::is_total_send_deadline_error(&error)
                || self.send_deadline.is_some_and(|deadline| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) && Instant::now() >= deadline
                })
            {
                self.tracker.record_send_deadline_abort();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    crate::pg_transport::PG_TOTAL_SEND_DEADLINE_EXCEEDED,
                ));
            }
            self.tracker.record_output_write_failure();
            return Err(error);
        }
        self.wire_bytes_sent = self.wire_bytes_sent.saturating_add(frame_bytes);
        if tag == b'D' {
            self.emitted_data_rows = self.emitted_data_rows.saturating_add(1);
        }
        self.release_frame(frame_bytes);
        let _ = is_extended;
        #[cfg(test)]
        if tag == b'D' {
            maybe_pause_after_data_row_barrier(
                socket,
                is_extended,
                self.emitted_data_rows,
                self.wire_bytes_sent,
                self.remaining_bytes,
                cancel,
            );
        }
        Ok(frame_bytes)
    }

    pub(crate) fn release_frame(&mut self, frame_bytes: usize) {
        let released = frame_bytes.min(self.remaining_bytes);
        if released > 0 {
            self.remaining_bytes -= released;
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_pending_send_bytes =
                state.active_pending_send_bytes.saturating_sub(released);
            state.refresh_peaks();
            drop(state);
            self.tracker.pending_send_cv.notify_all();
        }
    }
}

impl Drop for PgPendingSendGuard {
    fn drop(&mut self) {
        if self.remaining_bytes > 0 {
            let mut state = self
                .tracker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_pending_send_bytes = state
                .active_pending_send_bytes
                .saturating_sub(self.remaining_bytes);
            state.refresh_peaks();
            drop(state);
            self.tracker.pending_send_cv.notify_all();
        }
    }
}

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
        if index
            .IndexPartSpecifications
            .iter()
            .any(|part| part.Length != -1)
        {
            return Err((
                "0A000",
                "PostgreSQL prefix index declarations are unsupported".into(),
            ));
        }
        "CREATE INDEX"
    } else if node.is::<ast::CreateViewStmt>() {
        "CREATE VIEW"
    } else if let Some(table) = node.downcast_ref::<ast::CreateTableStmt>() {
        if table.Constraints.iter().any(|constraint| {
            constraint
                .Keys
                .iter()
                .any(|part| part.Length != -1 || part.Expr.is_some())
        }) {
            return Err((
                "0A000",
                "PostgreSQL prefix and expression index declarations are unsupported".into(),
            ));
        }
        if table
            .Options
            .iter()
            .any(|option| option.Tp == ast::TableOptionType::Collate)
            || table.Cols.iter().any(|column| {
                column
                    .Options
                    .iter()
                    .any(|option| option.Tp == ast::ColumnOptionType::Collate)
            })
        {
            return Err((
                "0A000",
                "PostgreSQL explicit column or table COLLATE declarations are unsupported".into(),
            ));
        }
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
fn invalid_encoding(message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        astersql_session::runtime::PgFunctionError {
            state: "22021",
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
        },
    )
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
        return Err(invalid_encoding(
            "invalid byte sequence for encoding \"UTF8\": 0x00",
        ));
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
    let text = std::str::from_utf8(&text)
        .map_err(|_| invalid_encoding("invalid byte sequence for encoding \"UTF8\""))?;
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

fn check_binary_output_supported(oid: u32) -> io::Result<()> {
    if matches!(
        oid,
        16 | 17
            | 18
            | 19
            | 20
            | 21
            | 22
            | 23
            | 24
            | 25
            | 26
            | 28
            | 30
            | 114
            | 194
            | 199
            | 700
            | 701
            | 705
            | 1000
            | 1001
            | 1003
            | 1005
            | 1007
            | 1009
            | 1014
            | 1015
            | 1016
            | 1021
            | 1022
            | 1028
            | 1034
            | 1042
            | 1043
            | 1082
            | 1083
            | 1114
            | 1115
            | 1182
            | 1183
            | 1184
            | 1185
            | 1186
            | 1187
            | 1231
            | 1700
            | 2205
            | 2206
            | 2249
            | 2950
            | 2951
            | 3802
            | 3807
            | 3904
            | 3906
    ) {
        Ok(())
    } else {
        Err(invalid("unsupported binary result type"))
    }
}

pub(crate) fn encode_formats_interval(
    result: &QueryResult,
    command: &str,
    formats: &[usize],
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
) -> io::Result<Vec<(u8, Vec<u8>)>> {
    encode_formats_interval_with_budget(
        result,
        command,
        formats,
        interval_style,
        PgOutputBoundsBudget::default(),
        None,
    )
}

/// Outcome of encoding a PostgreSQL query result under both per-item
/// (`Field`/`Row`/`Frame`) and cumulative `DataRow` output byte budgets.
pub(crate) enum PgEncodedResultOutcome {
    /// All rows fit within both per-item bounds and `max_cumulative_output_bytes`.
    Complete {
        messages: Vec<(u8, Vec<u8>)>,
        cumulative_data_row_bytes: usize,
    },
    /// Per-item bounds passed for every encoded row in the prefix, then the
    /// next `DataRow` crossed `max_cumulative_output_bytes`. `prefix_messages`
    /// contains only complete, safe frames (never `CommandComplete`, never the
    /// offending row; empty when 0 `DataRow` frames fit).
    CumulativeExceeded {
        prefix_messages: Vec<(u8, Vec<u8>)>,
        cumulative_data_row_bytes: usize,
        error: io::Error,
    },
}

pub(crate) fn encode_formats_interval_with_budget(
    result: &QueryResult,
    command: &str,
    formats: &[usize],
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
    budget: PgOutputBoundsBudget,
    tracker: Option<&PgResultMaterializationTracker>,
) -> io::Result<Vec<(u8, Vec<u8>)>> {
    match encode_formats_interval_with_cumulative_budget(
        result,
        command,
        formats,
        interval_style,
        budget,
        0,
        usize::MAX,
        tracker,
    )? {
        PgEncodedResultOutcome::Complete { messages, .. } => Ok(messages),
        PgEncodedResultOutcome::CumulativeExceeded { error, .. } => Err(error),
    }
}

/// Validate result metadata and encode the PostgreSQL `RowDescription` (`'T'`)
/// frame body along with the resolved `(oid, typlen)` pairs for every column.
pub(crate) fn encode_row_description_and_types(
    result: &QueryResult,
    command: &str,
    formats: &[usize],
    budget: PgOutputBoundsBudget,
) -> io::Result<(Vec<(u32, i16)>, Vec<u8>)> {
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
    if result.columns.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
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
    let col_name_lens = result
        .columns
        .iter()
        .map(|column| column.name.len())
        .collect::<Vec<_>>();
    let (desc_bytes, _) = checked_output_row_description_bytes(&col_name_lens, budget)?;
    let mut body = Vec::with_capacity(desc_bytes);
    body.extend_from_slice(&count(result.columns.len())?.to_be_bytes());
    for (index, (column, (oid, size))) in result.columns.iter().zip(&types).enumerate() {
        if formats.get(index) == Some(&1) {
            check_binary_output_supported(*oid)?;
        }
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
        body.extend_from_slice(&(formats.get(index).copied().unwrap_or(0) as i16).to_be_bytes());
    }
    debug_assert_eq!(body.len(), desc_bytes);
    Ok((types, body))
}

/// Encode a single canonical `Value` row into a PostgreSQL `DataRow` (`'D'`)
/// frame body under `budget`, updating `peak_field_bytes` with the largest
/// encoded non-NULL field in the row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_single_data_row(
    columns_len: usize,
    native_types: &[NativeType],
    row: &[Value],
    types: &[(u32, i16)],
    formats: &[usize],
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
    budget: PgOutputBoundsBudget,
    peak_field_bytes: &mut usize,
) -> io::Result<Vec<u8>> {
    if row.len() != columns_len {
        return Err(invalid("result column count mismatch"));
    }
    let mut row_bytes = checked_output_row_base_bytes(row.len(), budget)?;
    let mut precheck_row_bytes = row_bytes;
    for (index, (value, (oid, _))) in row.iter().zip(types).enumerate() {
        let binary = formats.get(index) == Some(&1);
        if let Some(known_len) = known_encoded_field_len(value, *oid, binary, budget)? {
            precheck_row_bytes =
                checked_output_row_add_field(precheck_row_bytes, Some(known_len), budget)?;
        }
    }
    let mut body = Vec::with_capacity(precheck_row_bytes);
    body.extend_from_slice(&count(row.len())?.to_be_bytes());
    for (index, (value, (oid, _))) in row.iter().zip(types).enumerate() {
        // This adapter is the explicit native-result bridge. Validate a
        // typed MySQL duration before the PG codec parses day-time text:
        // a legal negative/long TIME is an unsupported conversion, not
        // malformed PG input. Both result formats share this boundary.
        if native_types[index].code == 11 {
            if let Value::Text(text) = value {
                let native = &native_types[index];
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
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                }
            }
        }
        let binary = formats.get(index) == Some(&1);
        let text = if binary {
            if *oid == 2249 {
                match value_text(value, *oid)? {
                    None => None,
                    Some(text) => Some(record_binary(
                        std::str::from_utf8(&text).map_err(|_| invalid("invalid record UTF8"))?,
                        native_types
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
                            .map(|v| PgArrayElement::Text(v.format_with_style(interval_style)))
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
                    let text =
                        std::str::from_utf8(&text).map_err(|_| invalid("invalid interval UTF8"))?;
                    let v = text
                        .parse::<astersql_types::pg_temporal::PgInterval>()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    Ok::<_, io::Error>(v.format_with_style(interval_style).into_bytes())
                })
                .transpose()?
        } else {
            value_text(value, *oid)?
        };
        if native_types[index].code == 7 && text.is_some() {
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
                return Err(invalid_encoding(
                    "invalid byte sequence for encoding \"UTF8\": 0x00",
                ));
            }
            let field_wire_len =
                checked_output_field_length(text.len(), budget.max_output_field_bytes)?;
            row_bytes = checked_output_row_add_field(row_bytes, Some(text.len()), budget)?;
            *peak_field_bytes = (*peak_field_bytes).max(text.len());
            body.extend_from_slice(&field_wire_len.to_be_bytes());
            body.extend_from_slice(&text);
        } else {
            body.extend_from_slice(&(-1i32).to_be_bytes());
        }
    }
    debug_assert_eq!(body.len(), row_bytes);
    checked_output_frame_wire_length(body.len(), budget.max_output_frame_bytes)?;
    Ok(body)
}

fn encode_command_complete_body(
    result: &QueryResult,
    command: &str,
    budget: PgOutputBoundsBudget,
) -> io::Result<Vec<u8>> {
    let completion = match command {
        "SELECT" => format!("SELECT {}", result.rows.len()),
        "INSERT" => format!("INSERT 0 {}", result.state.affected_rows),
        "UPDATE" | "DELETE" => format!("{command} {}", result.state.affected_rows),
        _ => command.into(),
    };
    let completion_body = [completion.as_bytes(), b"\0"].concat();
    checked_output_frame_wire_length(completion_body.len(), budget.max_output_frame_bytes)?;
    Ok(completion_body)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_formats_interval_with_cumulative_budget(
    result: &QueryResult,
    command: &str,
    formats: &[usize],
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
    budget: PgOutputBoundsBudget,
    initial_cumulative_bytes: usize,
    max_cumulative_output_bytes: usize,
    tracker: Option<&PgResultMaterializationTracker>,
) -> io::Result<PgEncodedResultOutcome> {
    let mut peak_field_bytes: usize = 0;
    let mut peak_row_bytes: usize = 0;
    let mut peak_frame_bytes: usize = 0;
    let encoded = (|| -> io::Result<PgEncodedResultOutcome> {
        let (types, desc_body) =
            encode_row_description_and_types(result, command, formats, budget)?;
        let mut messages = Vec::new();
        let mut cumulative_bytes = initial_cumulative_bytes;
        let mut emitted_data_rows = 0usize;
        if !result.columns.is_empty() {
            peak_frame_bytes = peak_frame_bytes.max(desc_body.len());
            messages.push((b'T', desc_body));
            for row in &result.rows {
                let body = encode_single_data_row(
                    result.columns.len(),
                    &result.native_types,
                    row,
                    &types,
                    formats,
                    interval_style,
                    budget,
                    &mut peak_field_bytes,
                )?;
                let frame_wire_bytes = encoded_message_wire_bytes(&body);
                match checked_cumulative_output_add_frame(
                    cumulative_bytes,
                    frame_wire_bytes,
                    max_cumulative_output_bytes,
                ) {
                    Ok(next_cumulative) => {
                        cumulative_bytes = next_cumulative;
                        peak_row_bytes = peak_row_bytes.max(body.len());
                        peak_frame_bytes = peak_frame_bytes.max(body.len());
                        emitted_data_rows += 1;
                        messages.push((b'D', body));
                    }
                    Err(cumulative_err) => {
                        if emitted_data_rows == 0 {
                            messages.clear();
                        }
                        return Ok(PgEncodedResultOutcome::CumulativeExceeded {
                            prefix_messages: messages,
                            cumulative_data_row_bytes: cumulative_bytes,
                            error: cumulative_err,
                        });
                    }
                }
            }
        }
        let completion_body = encode_command_complete_body(result, command, budget)?;
        peak_frame_bytes = peak_frame_bytes.max(completion_body.len());
        messages.push((b'C', completion_body));
        Ok(PgEncodedResultOutcome::Complete {
            messages,
            cumulative_data_row_bytes: cumulative_bytes,
        })
    })();
    match &encoded {
        Ok(_) => {
            if let Some(tracker) = tracker {
                tracker.record_output_bounds_sample(
                    peak_field_bytes,
                    peak_row_bytes,
                    peak_frame_bytes,
                );
            }
        }
        Err(error) => {
            if let (Some(tracker), Some(kind)) = (tracker, output_bound_error_kind(error)) {
                tracker.record_output_bound_rejection(kind);
            }
        }
    }
    encoded
}

pub(crate) fn write_result(
    socket: &mut impl io::Write,
    result: &QueryResult,
    command: &str,
    style: astersql_types::pg_temporal::PgIntervalStyle,
) -> io::Result<()> {
    write_result_with_budget(
        socket,
        result,
        command,
        style,
        PgOutputBoundsBudget::default(),
        None,
    )
}

pub(crate) fn write_result_with_budget(
    socket: &mut impl io::Write,
    result: &QueryResult,
    command: &str,
    style: astersql_types::pg_temporal::PgIntervalStyle,
    budget: PgOutputBoundsBudget,
    tracker: Option<&PgResultMaterializationTracker>,
) -> io::Result<()> {
    let mut cumulative_bytes = 0usize;
    let cumulative_budget = tracker.map_or_else(
        PgCumulativeOutputBudget::default,
        PgResultMaterializationTracker::cumulative_output_budget,
    );
    write_result_with_cumulative_budget(
        socket,
        result,
        command,
        style,
        budget,
        &mut cumulative_bytes,
        cumulative_budget,
        tracker,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_result_with_cumulative_budget(
    socket: &mut impl io::Write,
    result: &QueryResult,
    command: &str,
    style: astersql_types::pg_temporal::PgIntervalStyle,
    budget: PgOutputBoundsBudget,
    cumulative_bytes: &mut usize,
    cumulative_budget: PgCumulativeOutputBudget,
    tracker: Option<&PgResultMaterializationTracker>,
) -> io::Result<()> {
    match encode_formats_interval_with_cumulative_budget(
        result,
        command,
        &[],
        style,
        budget,
        *cumulative_bytes,
        cumulative_budget.max_cumulative_output_bytes,
        tracker,
    )? {
        PgEncodedResultOutcome::Complete {
            messages,
            cumulative_data_row_bytes,
        } => {
            *cumulative_bytes = cumulative_data_row_bytes;
            if let Some(tracker) = tracker {
                tracker.record_cumulative_output_sample(cumulative_data_row_bytes);
            }
            for (tag, body) in messages {
                write_message_with_max_frame_bytes(
                    socket,
                    tag,
                    &body,
                    budget.max_output_frame_bytes,
                )?;
            }
            Ok(())
        }
        PgEncodedResultOutcome::CumulativeExceeded {
            prefix_messages,
            cumulative_data_row_bytes,
            error,
        } => {
            *cumulative_bytes = cumulative_data_row_bytes;
            if let Some(tracker) = tracker {
                tracker.record_cumulative_output_sample(cumulative_data_row_bytes);
                tracker.record_output_bound_rejection(PgOutputBoundKind::Cumulative);
            }
            for (tag, body) in prefix_messages {
                write_message_with_max_frame_bytes(
                    socket,
                    tag,
                    &body,
                    budget.max_output_frame_bytes,
                )?;
            }
            Err(error)
        }
    }
}

/// Write a PostgreSQL simple-query result while recording symmetric materialization,
/// encoding, and bounded pending-send byte accounting plus per-stage timings.
/// Enforces configured output field/row/frame, cumulative, and bounded pending-send
/// budgets at safe frame boundaries. When total encoded wire bytes fit within the
/// pending-send ceiling, the result is encoded in a single batch before writing
/// `RowDescription`; when it exceeds the ceiling, completed frames are flushed in
/// bounded chunks (`<= min(max_pending_send_bytes_per_conn, max_global_pending_send_bytes)`)
/// so slow readers apply backpressure without unbounded pending-send queue growth.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_result_observed(
    socket: &mut crate::pg_transport::PgTransport,
    result: &QueryResult,
    command: &str,
    style: astersql_types::pg_temporal::PgIntervalStyle,
    tracker: &Arc<PgResultMaterializationTracker>,
    cancel: Option<&crate::conn::CancellationToken>,
    shutdown: Option<&AtomicBool>,
    exec_duration: Duration,
    query_started: Instant,
) -> io::Result<()> {
    let mut cumulative_bytes = 0usize;
    write_result_observed_with_cumulative_budget(
        socket,
        result,
        command,
        style,
        tracker,
        cancel,
        shutdown,
        &mut cumulative_bytes,
        exec_duration,
        query_started,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_result_observed_with_cumulative_budget(
    socket: &mut crate::pg_transport::PgTransport,
    result: &QueryResult,
    command: &str,
    style: astersql_types::pg_temporal::PgIntervalStyle,
    tracker: &Arc<PgResultMaterializationTracker>,
    cancel: Option<&crate::conn::CancellationToken>,
    shutdown: Option<&AtomicBool>,
    cumulative_bytes: &mut usize,
    exec_duration: Duration,
    query_started: Instant,
) -> io::Result<()> {
    let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
    if is_shutdown() {
        socket.mark_framing_broken();
        tracker.record_output_write_failure();
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "PostgreSQL service shutting down during response send",
        ));
    }
    if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
        return Err(send_cancelled_error());
    }
    let budget = tracker.output_bounds_budget();
    let cumulative_budget = tracker.cumulative_output_budget();
    let pending_budget = tracker.pending_send_budget();
    let effective_chunk_limit = pending_budget.effective_chunk_limit();
    let send_deadline = Instant::now() + tracker.total_send_deadline();
    let mut send_scope = match crate::pg_transport::PgResponseSendScope::enter(socket, send_deadline)
    {
        Ok(scope) => scope,
        Err(error) => {
            if crate::pg_transport::is_total_send_deadline_error(&error) {
                tracker.record_send_deadline_abort();
            } else {
                tracker.record_output_write_failure();
            }
            return Err(error);
        }
    };
    let source_rows_bytes = source_rows_memory_bytes(&result.rows);
    let _source_guard = tracker.track_source_rows(source_rows_bytes);

    let mut peak_field_bytes: usize = 0;
    let mut peak_row_bytes: usize = 0;
    let mut peak_frame_bytes: usize = 0;
    let mut encode_duration = Duration::ZERO;
    let mut send_duration = Duration::ZERO;
    let mut first_data_row_offset: Option<u64> = None;
    let mut wire_bytes_sent: usize = 0;
    let mut total_encoded_bytes: usize = 0;
    let mut emitted_or_buffered_data_rows: usize = 0;
    let mut any_frame_sent = false;

    let mut chunk: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut chunk_bytes: usize = 0;
    let mut chunk_encoded_guard = PgEncodedMessagesGuard::new_empty(tracker);
    let mut pending_guard = PgPendingSendGuard::new_with_deadline(tracker, send_deadline);

    macro_rules! flush_chunk {
        ($is_backpressure:expr) => {{
            if !chunk.is_empty() {
                if $is_backpressure {
                    pending_guard.record_backpressure_flush();
                }
                let batch = std::mem::take(&mut chunk);
                let batch_guard = std::mem::replace(
                    &mut chunk_encoded_guard,
                    PgEncodedMessagesGuard::new_empty(tracker),
                );
                debug_assert_eq!(chunk_bytes, batch_guard.bytes());
                chunk_bytes = 0;
                pending_guard.load_encoded_chunk(batch_guard, pending_budget, cancel, shutdown)?;
                let send_started = Instant::now();
                for (tag, body) in batch {
                    let frame_bytes = pending_guard.write_observed_frame(
                        send_scope.transport(),
                        tag,
                        &body,
                        budget.max_output_frame_bytes,
                        false,
                        cancel,
                        shutdown,
                    )?;
                    any_frame_sent = true;
                    wire_bytes_sent = wire_bytes_sent.saturating_add(frame_bytes);
                    if tag == b'D' && first_data_row_offset.is_none() {
                        first_data_row_offset =
                            Some(query_started.elapsed().as_nanos().min(u64::MAX as u128) as u64);
                    }
                }
                send_duration = send_duration.saturating_add(send_started.elapsed());
            }
        }};
    }

    let enc_meta_started = Instant::now();
    let (types, desc_body) =
        match encode_row_description_and_types(result, command, &[], budget) {
            Ok(pair) => pair,
            Err(error) => {
                if let Some(kind) = output_bound_error_kind(&error) {
                    tracker.record_output_bound_rejection(kind);
                }
                return Err(error);
            }
        };
    encode_duration = encode_duration.saturating_add(enc_meta_started.elapsed());

    if !result.columns.is_empty() {
        let desc_wire_bytes = encoded_message_wire_bytes(&desc_body);
        if let Err(error) = checked_pending_send_single_frame_bytes(desc_wire_bytes, pending_budget)
        {
            tracker.record_output_bound_rejection(PgOutputBoundKind::PendingSend);
            return Err(error);
        }
        peak_frame_bytes = peak_frame_bytes.max(desc_body.len());
        chunk.push((b'T', desc_body));
        chunk_bytes = chunk_bytes.saturating_add(desc_wire_bytes);
        chunk_encoded_guard.add_bytes(desc_wire_bytes);
        total_encoded_bytes = total_encoded_bytes.saturating_add(desc_wire_bytes);

        for row in &result.rows {
            if is_shutdown() {
                chunk.clear();
                chunk_encoded_guard.clear();
                send_scope.transport().mark_framing_broken();
                tracker.record_output_write_failure();
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "PostgreSQL service shutting down during response send",
                ));
            }
            if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                chunk.clear();
                chunk_encoded_guard.clear();
                return Err(send_cancelled_error());
            }
            let enc_row_started = Instant::now();
            let row_encoded = encode_single_data_row(
                result.columns.len(),
                &result.native_types,
                row,
                &types,
                &[],
                style,
                budget,
                &mut peak_field_bytes,
            );
            encode_duration = encode_duration.saturating_add(enc_row_started.elapsed());

            let body = match row_encoded {
                Ok(body) => body,
                Err(error) => {
                    if let Some(kind) = output_bound_error_kind(&error) {
                        tracker.record_output_bound_rejection(kind);
                    }
                    if any_frame_sent {
                        flush_chunk!(false);
                    } else {
                        chunk.clear();
                        chunk_encoded_guard.clear();
                    }
                    return Err(error);
                }
            };
            let frame_wire_bytes = encoded_message_wire_bytes(&body);

            let next_cumulative = match checked_cumulative_output_add_frame(
                *cumulative_bytes,
                frame_wire_bytes,
                cumulative_budget.max_cumulative_output_bytes,
            ) {
                Ok(next) => next,
                Err(cumulative_err) => {
                    tracker.record_output_bounds_sample(
                        peak_field_bytes,
                        peak_row_bytes,
                        peak_frame_bytes,
                    );
                    tracker.record_cumulative_output_sample(*cumulative_bytes);
                    tracker.record_output_bound_rejection(PgOutputBoundKind::Cumulative);
                    if emitted_or_buffered_data_rows == 0 && !any_frame_sent {
                        chunk.clear();
                        chunk_encoded_guard.clear();
                    } else {
                        flush_chunk!(false);
                    }
                    return Err(cumulative_err);
                }
            };

            if let Err(pending_err) =
                checked_pending_send_single_frame_bytes(frame_wire_bytes, pending_budget)
            {
                tracker.record_output_bounds_sample(
                    peak_field_bytes,
                    peak_row_bytes,
                    peak_frame_bytes,
                );
                tracker.record_cumulative_output_sample(*cumulative_bytes);
                tracker.record_output_bound_rejection(PgOutputBoundKind::PendingSend);
                if emitted_or_buffered_data_rows == 0 && !any_frame_sent {
                    chunk.clear();
                    chunk_encoded_guard.clear();
                } else {
                    flush_chunk!(false);
                }
                return Err(pending_err);
            }

            if chunk_bytes > 0
                && chunk_bytes.saturating_add(frame_wire_bytes) > effective_chunk_limit
            {
                flush_chunk!(true);
                if is_shutdown() {
                    send_scope.transport().mark_framing_broken();
                    tracker.record_output_write_failure();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "PostgreSQL service shutting down during response send",
                    ));
                }
                if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
                    return Err(send_cancelled_error());
                }
                if !send_scope.transport().is_peer_alive() {
                    send_scope.transport().mark_framing_broken();
                    tracker.record_output_write_failure();
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "peer disconnected during PostgreSQL response send",
                    ));
                }
            }

            *cumulative_bytes = next_cumulative;
            peak_row_bytes = peak_row_bytes.max(body.len());
            peak_frame_bytes = peak_frame_bytes.max(body.len());
            emitted_or_buffered_data_rows = emitted_or_buffered_data_rows.saturating_add(1);
            chunk.push((b'D', body));
            chunk_bytes = chunk_bytes.saturating_add(frame_wire_bytes);
            chunk_encoded_guard.add_bytes(frame_wire_bytes);
            total_encoded_bytes = total_encoded_bytes.saturating_add(frame_wire_bytes);
        }
    }

    if is_shutdown() {
        chunk.clear();
        chunk_encoded_guard.clear();
        send_scope.transport().mark_framing_broken();
        tracker.record_output_write_failure();
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "PostgreSQL service shutting down during response send",
        ));
    }
    if cancel.is_some_and(crate::conn::CancellationToken::is_cancelled) {
        chunk.clear();
        chunk_encoded_guard.clear();
        return Err(send_cancelled_error());
    }
    let enc_done_started = Instant::now();
    let completion_body = match encode_command_complete_body(result, command, budget) {
        Ok(body) => body,
        Err(error) => {
            if let Some(kind) = output_bound_error_kind(&error) {
                tracker.record_output_bound_rejection(kind);
            }
            if any_frame_sent {
                flush_chunk!(false);
            } else {
                chunk.clear();
                chunk_encoded_guard.clear();
            }
            return Err(error);
        }
    };
    encode_duration = encode_duration.saturating_add(enc_done_started.elapsed());
    let completion_wire_bytes = encoded_message_wire_bytes(&completion_body);
    if let Err(pending_err) =
        checked_pending_send_single_frame_bytes(completion_wire_bytes, pending_budget)
    {
        tracker.record_output_bounds_sample(peak_field_bytes, peak_row_bytes, peak_frame_bytes);
        tracker.record_cumulative_output_sample(*cumulative_bytes);
        tracker.record_output_bound_rejection(PgOutputBoundKind::PendingSend);
        if any_frame_sent {
            flush_chunk!(false);
        } else {
            chunk.clear();
            chunk_encoded_guard.clear();
        }
        return Err(pending_err);
    }

    if chunk_bytes > 0
        && chunk_bytes.saturating_add(completion_wire_bytes) > effective_chunk_limit
    {
        flush_chunk!(true);
    }
    peak_frame_bytes = peak_frame_bytes.max(completion_body.len());
    chunk.push((b'C', completion_body));
    chunk_bytes = chunk_bytes.saturating_add(completion_wire_bytes);
    chunk_encoded_guard.add_bytes(completion_wire_bytes);
    total_encoded_bytes = total_encoded_bytes.saturating_add(completion_wire_bytes);

    tracker.record_output_bounds_sample(peak_field_bytes, peak_row_bytes, peak_frame_bytes);
    tracker.record_cumulative_output_sample(*cumulative_bytes);

    flush_chunk!(false);
    debug_assert_eq!(chunk_bytes, 0);
    debug_assert!(any_frame_sent);

    let blocked_send_events = pending_guard.blocked_send_events();
    let max_frame_write_nanos = pending_guard.max_frame_write_nanos();
    let peak_pending_send_bytes = pending_guard.peak_pending_send_bytes();
    let pending_send_backpressure_flushes = pending_guard.backpressure_flushes();
    drop(pending_guard);
    tracker.record_completion(PgQueryCompletionRecord {
        is_extended: false,
        row_count: result.rows.len(),
        has_binary_column: false,
        exec_duration,
        encode_duration,
        send_duration,
        first_data_row_send_offset_nanos: first_data_row_offset,
        source_rows_bytes,
        encoded_messages_bytes: total_encoded_bytes,
        copied_slice_bytes: 0,
        wire_bytes_sent,
        blocked_send_events,
        max_frame_write_nanos,
        peak_pending_send_bytes,
        pending_send_backpressure_flushes,
    });
    Ok(())
}

/// Preserve calendar and output-bound diagnostics carried by the I/O encoder
/// without changing unrelated unsupported-codec errors.
pub(crate) fn encoding_sqlstate(error: &io::Error) -> &'static str {
    if error
        .get_ref()
        .and_then(|source| source.downcast_ref::<PgOutputBoundError>())
        .is_some()
    {
        return "54000";
    }
    if let Some(function) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<astersql_session::runtime::PgFunctionError>())
    {
        return function.state;
    }
    if let Some(temporal) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<astersql_types::pg_temporal::PgTemporalError>())
    {
        return temporal.sqlstate();
    }
    if let Some(json) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<astersql_types::pg_json::PgJsonError>())
    {
        return json.sqlstate();
    }
    if let Some(jsonb) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<astersql_types::pg_jsonb::PgJsonbError>())
    {
        return jsonb.sqlstate();
    }
    if let Some(uuid) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<astersql_types::pg_uuid::PgUuidError>())
    {
        return uuid.sqlstate();
    }
    "0A000"
}

/// Fetch the worker setting only for interval results; other SQL traffic does
/// not need an additional worker round trip.
pub(crate) fn interval_style(
    result: &QueryResult,
    context: &dyn crate::conn::TiDBContext,
) -> crate::conn::ConnResult<astersql_types::pg_temporal::PgIntervalStyle> {
    interval_style_for_native_types(&result.native_types, context)
}

/// Fetch the worker interval style setting when any output column carries a
/// PostgreSQL interval or interval array type.
pub(crate) fn interval_style_for_native_types(
    native_types: &[NativeType],
    context: &dyn crate::conn::TiDBContext,
) -> crate::conn::ConnResult<astersql_types::pg_temporal::PgIntervalStyle> {
    if native_types.iter().any(|tp| {
        tp.code == astersql_parser_mysql::r#type::TypePgInterval
            || tp.postgresql_array_element
                == Some(astersql_session::runtime::PostgreSQLArrayElement::Interval)
    }) {
        context.pg_interval_style(None)
    } else {
        Ok(Default::default())
    }
}

/// Resolve and validate PostgreSQL OIDs for COPY OUT columns before sending `H`.
pub(crate) fn copy_out_column_oids(
    columns: &[ColumnInfo],
    native_types: &[NativeType],
) -> io::Result<Vec<u32>> {
    if columns.len() != native_types.len() {
        return Err(invalid("engine type metadata count mismatch"));
    }
    columns
        .iter()
        .zip(native_types)
        .map(|(column, native)| pg_type(column, Some(native)).map(|(oid, _)| oid))
        .collect()
}

/// Format a single real cell value using the canonical PG text encoder shared
/// with SELECT result encoding (returning `None` for SQL NULL).
pub(crate) fn encode_copy_text_cell(
    value: &Value,
    oid: u32,
    native: &NativeType,
    interval_style: astersql_types::pg_temporal::PgIntervalStyle,
) -> io::Result<Option<Vec<u8>>> {
    if native.code == 11
        && let Value::Text(text) = value
        && let Ok((duration, false)) = astersql_types::time::ParseDuration(
            &astersql_types::time::StrictContext,
            text,
            if native.decimal == -1 {
                6
            } else {
                native.decimal as i32
            },
        )
    {
        astersql_types::pg_temporal::PgTime::from_mysql_duration(duration)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    }
    let text = if oid == 1187 {
        value_text(value, oid)?
            .map(|text| {
                use astersql_types::pg_array::{PgArray, PgArrayElement};
                let array = PgArray::from_text_with(&text, 25, -1, b',', |text, _| {
                    text.parse::<astersql_types::pg_temporal::PgInterval>()
                        .map(|v| PgArrayElement::Text(v.format_with_style(interval_style)))
                })
                .map_err(|_| invalid("invalid interval array result"))?;
                array
                    .to_text(b',')
                    .map(String::into_bytes)
                    .map_err(|e| invalid(&e.to_string()))
            })
            .transpose()?
    } else if oid == 1186 {
        value_text(value, oid)?
            .map(|text| {
                let text = std::str::from_utf8(&text)
                    .map_err(|_| invalid_encoding("invalid byte sequence for encoding \"UTF8\""))?;
                let v = text
                    .parse::<astersql_types::pg_temporal::PgInterval>()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok::<_, io::Error>(v.format_with_style(interval_style).into_bytes())
            })
            .transpose()?
    } else {
        value_text(value, oid)?
    };
    if native.code == 7 && text.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            astersql_types::pg_temporal::PgTemporalError::TimestampBridge,
        ));
    }
    if let Some(ref bytes) = text
        && bytes.contains(&0)
    {
        return Err(invalid_encoding(
            "invalid byte sequence for encoding \"UTF8\": 0x00",
        ));
    }
    Ok(text)
}

/// Validate that every COPY OUT column OID (and any nested record layout) has a
/// registered PostgreSQL binary output codec before emitting `CopyOutResponse` (`H`).
pub(crate) fn validate_copy_binary_columns(
    column_oids: &[u32],
    native_types: &[NativeType],
) -> io::Result<()> {
    if column_oids.len() != native_types.len() {
        return Err(invalid("engine type metadata count mismatch"));
    }
    fn check_record_fields(
        fields: &[astersql_session::runtime::PostgreSQLRecordField],
    ) -> io::Result<()> {
        for field in fields {
            check_binary_output_supported(field.oid)?;
            if field.oid == 2249 {
                let nested = field
                    .fields
                    .as_deref()
                    .ok_or_else(|| invalid("missing nested record layout"))?;
                check_record_fields(nested)?;
            }
        }
        Ok(())
    }
    for (&oid, native) in column_oids.iter().zip(native_types) {
        check_binary_output_supported(oid)?;
        if oid == 2249 {
            let fields = native
                .postgresql_record_fields
                .as_deref()
                .ok_or_else(|| invalid("missing record field layout"))?;
            check_record_fields(fields)?;
        }
    }
    Ok(())
}

/// Format a single real cell value using the canonical PostgreSQL binary encoder
/// shared with Extended Query binary result encoding (returning `None` for SQL NULL).
pub(crate) fn encode_copy_binary_cell(
    value: &Value,
    oid: u32,
    native: &NativeType,
) -> io::Result<Option<Vec<u8>>> {
    if native.code == 11
        && let Value::Text(text) = value
        && let Ok((duration, false)) = astersql_types::time::ParseDuration(
            &astersql_types::time::StrictContext,
            text,
            if native.decimal == -1 {
                6
            } else {
                native.decimal as i32
            },
        )
    {
        astersql_types::pg_temporal::PgTime::from_mysql_duration(duration)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    }
    let bytes = if oid == 2249 {
        match value_text(value, oid)? {
            None => None,
            Some(text) => Some(record_binary(
                std::str::from_utf8(&text)
                    .map_err(|_| invalid_encoding("invalid byte sequence for encoding \"UTF8\""))?,
                native
                    .postgresql_record_fields
                    .as_deref()
                    .ok_or_else(|| invalid("missing record field layout"))?,
            )?),
        }
    } else {
        value_binary(value, oid)?
    };
    if native.code == 7 && bytes.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            astersql_types::pg_temporal::PgTemporalError::TimestampBridge,
        ));
    }
    Ok(bytes)
}
