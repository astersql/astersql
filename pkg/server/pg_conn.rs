// Copyright 2026 AsterSQL.
//! Independent PostgreSQL 3.0/3.2 negotiation and connection lifecycle.
use crate::conn::{
    AUTH_NATIVE_PASSWORD, AuthIdentity, AuthRequest, CancellationToken, ConnectionDomain,
    SessionDriver, TiDBContext,
};
use crate::pg_protocol::{
    MAX_STARTUP_LENGTH, MIN_STARTUP_LENGTH, PROTOCOL_VERSION, StartupError, parse_startup_message,
};
use crate::pg_scram::{ClientFirst, FinalError, MECHANISM, VerifiedScramIdentity};
use crate::pg_transport::{PG_IO_TIMEOUT, PgDeadlineIo, PgShutdown, PgTransport};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const SSL_REQUEST: u32 = 80877103;
pub(crate) const GSS_REQUEST: u32 = 80877104;
pub(crate) const CANCEL_REQUEST: u32 = 80877102;
pub(crate) const MIN_CANCEL_SECRET_LEN: usize = 4;
pub(crate) const MAX_CANCEL_SECRET_LEN: usize = 256;
pub(crate) const DEFAULT_CANCEL_SECRET_LEN_32: usize = 32;
pub(crate) const CANCEL_REQUEST_HEADER_LEN: usize = 12;
pub(crate) const MIN_CANCEL_REQUEST_LEN: usize =
    CANCEL_REQUEST_HEADER_LEN + MIN_CANCEL_SECRET_LEN;
pub(crate) const MAX_CANCEL_REQUEST_LEN: usize =
    CANCEL_REQUEST_HEADER_LEN + MAX_CANCEL_SECRET_LEN;
pub(crate) const MAX_MESSAGE: usize = 1 << 20;
// Count both frontend SCRAM frames, including the tag and length fields.
pub(crate) const MAX_SCRAM_WIRE_BYTES: usize = 8 * 1024;
const AUTHENTICATION_FAILURE: &str = "password authentication failed";

/// Frozen PostgreSQL connection-admission, input-frame, pipeline-inflight, and
/// extended-object budget baseline derived from Task 17 cost-curve measurements
/// (policy version `pg18-lifecycle-task17-v1`). Downstream tasks (18, 20, 21,
/// 22, 23, 24) consume these frozen units, scopes, rejection stages, and
/// reclaim deadlines; Task 17 performs observation and baseline freezing only
/// and does not enforce new quotas or configuration knobs.
///
/// Dedicated authentication exchange budgets (per-frame/cumulative/rounds/KDF
/// work/auth deadline) are frozen in `PG_FROZEN_AUTH_BUDGET_SPEC` (Task 19),
/// and COPY IN chunk/cumulative budgets remain owned by Task 33; this baseline
/// intentionally does not duplicate those subsystem budgets.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgFrozenAdmissionBudgetSpec {
    pub(crate) policy_version: &'static str,
    /// Total startup deadline from TCP accept through negotiation and
    /// StartupMessage completion (milliseconds, per-connection scope; Task 18).
    pub(crate) startup_total_deadline_ms: u64,
    /// Single initial negotiation/startup packet byte ceiling including the
    /// 4-byte length word (bytes, per-frame pre-alloc reject; aligns with
    /// `pg_protocol::MAX_STARTUP_LENGTH`).
    pub(crate) max_startup_packet_bytes: usize,
    /// Single Ready-phase frontend wire message length ceiling excluding the
    /// 1-byte tag (bytes, per-frame pre-alloc reject; aligns with `MAX_MESSAGE`).
    pub(crate) max_wire_message_bytes: usize,
    /// Single Simple Query (`Q`) or Parse (`P`) SQL text byte ceiling (bytes,
    /// per-message pre-parse/pre-exec reject; Task 20).
    pub(crate) max_sql_text_bytes: usize,
    /// Single Bind (`B`) parameter payload byte ceiling (bytes, per-parameter
    /// pre-decode/pre-alloc reject; Task 20).
    pub(crate) max_single_param_bytes: usize,
    /// Cumulative Bind (`B`) parameter payload byte ceiling across all
    /// parameters in one Bind frame (bytes, per-Bind pre-register reject; Task 20).
    pub(crate) max_bind_total_param_bytes: usize,
    /// Maximum parameter count in a single Parse/Bind message (count,
    /// per-message pre-alloc reject; Task 20).
    pub(crate) max_bind_param_count: usize,
    /// Maximum in-flight extended commands buffered between Sync boundaries per
    /// connection (count, per-connection pipeline scope, cleared on Sync; Task 21).
    pub(crate) max_pipeline_inflight_commands: usize,
    /// Maximum cumulative in-flight wire bytes buffered between Sync boundaries
    /// per connection (bytes, per-connection pipeline scope, cleared on Sync; Task 21).
    pub(crate) max_pipeline_inflight_bytes: usize,
    /// Maximum active prepared statements per connection (count, per-connection
    /// scope, Parse pre-register reject; Task 22).
    pub(crate) max_statements_per_conn: usize,
    /// Maximum cached prepared-statement bytes per connection (bytes,
    /// per-connection scope, Parse pre-register reject; Task 22).
    pub(crate) max_statement_cache_bytes_per_conn: usize,
    /// Maximum active portals per connection (count, per-connection scope, Bind
    /// pre-register reject; aligns with `PG_FROZEN_OUTPUT_BUDGET_SPEC`; Task 23).
    pub(crate) max_portals_per_conn: usize,
    /// Maximum cached portal bytes (args + description + encoded/pending frames)
    /// per connection (bytes, per-connection scope; aligns with
    /// `PG_FROZEN_OUTPUT_BUDGET_SPEC`; Task 23).
    pub(crate) max_portal_cached_bytes_per_conn: usize,
    /// Maximum concurrent unauthenticated connections accepted but not yet
    /// authenticated (count, server-global scope, accept-time reject; Task 24).
    pub(crate) max_unauthenticated_connections: usize,
    /// Maximum concurrent authenticated active PG connections (count,
    /// server-global scope, auth-promotion atomic reject; Task 24).
    pub(crate) max_authenticated_connections: usize,
    /// Maximum concurrent actively executing PG commands/queries (count,
    /// server-global scope, execute-entry reject; Task 24).
    pub(crate) max_active_executing_queries: usize,
    /// Maximum server-wide combined statement + portal object cache bytes
    /// (bytes, server-global scope, reuses `PgObjectResourceTracker`; Task 24).
    pub(crate) max_global_object_cache_bytes: usize,
    /// Maximum convergence deadline for releasing connection, worker, ID,
    /// context, in-flight, and object accounting on close/EOF/error/shutdown
    /// (milliseconds, global scope; aligns with `PG_FROZEN_OUTPUT_BUDGET_SPEC`).
    pub(crate) resource_reclaim_deadline_ms: u64,
}

#[allow(dead_code)]
pub(crate) const PG_FROZEN_ADMISSION_BUDGET_SPEC: PgFrozenAdmissionBudgetSpec =
    PgFrozenAdmissionBudgetSpec {
        policy_version: "pg18-lifecycle-task17-v1",
        startup_total_deadline_ms: 10_000,
        max_startup_packet_bytes: MAX_STARTUP_LENGTH,
        max_wire_message_bytes: MAX_MESSAGE,
        max_sql_text_bytes: 512 * 1024,
        max_single_param_bytes: 256 * 1024,
        max_bind_total_param_bytes: 512 * 1024,
        max_bind_param_count: 1_024,
        max_pipeline_inflight_commands: 256,
        max_pipeline_inflight_bytes: 2 * 1024 * 1024,
        max_statements_per_conn: 128,
        max_statement_cache_bytes_per_conn: 8 * 1024 * 1024,
        max_portals_per_conn: crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.max_portals_per_conn,
        max_portal_cached_bytes_per_conn:
            crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.max_portal_cached_bytes_per_conn,
        max_unauthenticated_connections: 64,
        max_authenticated_connections: 256,
        max_active_executing_queries: 128,
        max_global_object_cache_bytes: 256 * 1024 * 1024,
        resource_reclaim_deadline_ms:
            crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.resource_reclaim_deadline_ms,
    };

/// Frozen default total startup deadline from TCP accept through negotiation
/// and `StartupMessage` reception/validation (Task 17/18).
pub(crate) const PG_STARTUP_TOTAL_DEADLINE: Duration =
    Duration::from_millis(PG_FROZEN_ADMISSION_BUDGET_SPEC.startup_total_deadline_ms);

/// Active single-message SQL text and Bind/Parse parameter input budget
/// (defaults to `PG_FROZEN_ADMISSION_BUDGET_SPEC`, Task 20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgInputBudget {
    pub(crate) max_sql_text_bytes: usize,
    pub(crate) max_single_param_bytes: usize,
    pub(crate) max_bind_total_param_bytes: usize,
    pub(crate) max_bind_param_count: usize,
}

impl Default for PgInputBudget {
    fn default() -> Self {
        Self {
            max_sql_text_bytes: PG_FROZEN_ADMISSION_BUDGET_SPEC.max_sql_text_bytes,
            max_single_param_bytes: PG_FROZEN_ADMISSION_BUDGET_SPEC.max_single_param_bytes,
            max_bind_total_param_bytes: PG_FROZEN_ADMISSION_BUDGET_SPEC.max_bind_total_param_bytes,
            max_bind_param_count: PG_FROZEN_ADMISSION_BUDGET_SPEC.max_bind_param_count,
        }
    }
}

/// Wire overhead of the closing empty `Sync` (`'S'` + 4-byte length = 5 bytes)
/// reserved within every Sync-bounded pipeline segment so a legal segment at
/// exact budget `L` can always close with `Sync` without exceeding `L`.
pub(crate) const PG_PIPELINE_SYNC_WIRE_COMMANDS: usize = 1;
pub(crate) const PG_PIPELINE_SYNC_WIRE_BYTES: usize = 5;

/// Active per-connection Sync-bounded pipeline in-flight budget
/// (defaults to `PG_FROZEN_ADMISSION_BUDGET_SPEC`, Task 21).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgPipelineBudget {
    pub(crate) max_pipeline_inflight_commands: usize,
    pub(crate) max_pipeline_inflight_bytes: usize,
}

impl Default for PgPipelineBudget {
    fn default() -> Self {
        Self {
            max_pipeline_inflight_commands: PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_pipeline_inflight_commands,
            max_pipeline_inflight_bytes: PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_pipeline_inflight_bytes,
        }
    }
}

/// Active server-global PostgreSQL connection admission and active-execution
/// concurrency budget (defaults to `PG_FROZEN_ADMISSION_BUDGET_SPEC`, Task 24).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgServiceBudget {
    pub(crate) max_unauthenticated_connections: usize,
    pub(crate) max_authenticated_connections: usize,
    pub(crate) max_active_executing_queries: usize,
}

impl Default for PgServiceBudget {
    fn default() -> Self {
        Self {
            max_unauthenticated_connections: PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_unauthenticated_connections,
            max_authenticated_connections: PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_authenticated_connections,
            max_active_executing_queries: PG_FROZEN_ADMISSION_BUDGET_SPEC
                .max_active_executing_queries,
        }
    }
}

/// Frozen PostgreSQL authentication exchange budget and deadline specification
/// (policy version `pg18-lifecycle-task19-v1`). Covers single-frame wire bytes,
/// cumulative exchange wire bytes, frontend round count, SCRAM-SHA-256 KDF
/// iteration/salt bounds, total authentication wall-clock deadline, and
/// resource reclaim convergence deadline.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgFrozenAuthBudgetSpec {
    pub(crate) policy_version: &'static str,
    /// Maximum wire bytes (including 1-byte `'p'` tag and 4-byte length word)
    /// for a single frontend SASL frame (bytes, per-frame pre-alloc reject).
    pub(crate) max_auth_frame_wire_bytes: usize,
    /// Maximum cumulative wire bytes across all frontend SASL frames in a
    /// single authentication exchange, including headers (bytes, per-exchange
    /// pre-alloc reject).
    pub(crate) max_auth_cumulative_wire_bytes: usize,
    /// Maximum frontend rounds permitted in a single SCRAM-SHA-256 exchange
    /// (count: round 1 `SASLInitialResponse`, round 2 `SASLResponse`).
    pub(crate) max_auth_rounds: usize,
    /// Minimum SCRAM-SHA-256 PBKDF2 iteration count accepted at verifier import
    /// and runtime challenge admission (RFC 7677 floor).
    pub(crate) min_scram_iterations: i32,
    /// Maximum SCRAM-SHA-256 PBKDF2 iteration count accepted at verifier import
    /// and runtime challenge admission (pre-derivation ceiling).
    pub(crate) max_scram_iterations: i32,
    /// Maximum decoded SCRAM salt length in bytes accepted at verifier import
    /// and runtime challenge admission.
    pub(crate) max_scram_salt_bytes: usize,
    /// Total wall-clock deadline spanning the entire authentication exchange
    /// and session startup handoff through `ReadyForQuery` (milliseconds,
    /// per-connection scope).
    pub(crate) auth_total_deadline_ms: u64,
    /// Maximum convergence deadline for releasing authentication contexts,
    /// sockets, workers, connection IDs, and accounting on error, EOF,
    /// timeout, or server shutdown (milliseconds, global scope).
    pub(crate) resource_reclaim_deadline_ms: u64,
}

#[allow(dead_code)]
pub(crate) const PG_FROZEN_AUTH_BUDGET_SPEC: PgFrozenAuthBudgetSpec = PgFrozenAuthBudgetSpec {
    policy_version: "pg18-lifecycle-task19-v1",
    max_auth_frame_wire_bytes: MAX_SCRAM_WIRE_BYTES,
    max_auth_cumulative_wire_bytes: MAX_SCRAM_WIRE_BYTES,
    max_auth_rounds: 2,
    min_scram_iterations: 4_096,
    max_scram_iterations: 1_000_000,
    max_scram_salt_bytes: 1_024,
    auth_total_deadline_ms: 10_000,
    resource_reclaim_deadline_ms:
        crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.resource_reclaim_deadline_ms,
};

/// Frozen default total authentication deadline spanning all SCRAM rounds and
/// session identity/startup handoff through `ReadyForQuery` (Task 19).
pub(crate) const PG_AUTH_TOTAL_DEADLINE: Duration =
    Duration::from_millis(PG_FROZEN_AUTH_BUDGET_SPEC.auth_total_deadline_ms);

/// Point-in-time snapshot of server-wide PostgreSQL authentication exchange
/// activity, wire-byte/round/KDF peaks, and budget/deadline rejections.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgAuthExchangeSnapshot {
    pub(crate) active_exchanges: usize,
    pub(crate) peak_active_exchanges: usize,
    pub(crate) total_exchanges: u64,
    pub(crate) total_succeeded: u64,
    pub(crate) total_rejected_frame_budget: u64,
    pub(crate) total_rejected_kdf_budget: u64,
    pub(crate) total_rejected_deadline: u64,
    pub(crate) peak_frame_wire_bytes: usize,
    pub(crate) peak_cumulative_wire_bytes: usize,
    pub(crate) peak_rounds: usize,
    pub(crate) peak_scram_iterations: i32,
}

#[derive(Default)]
struct PgAuthExchangeState {
    active_exchanges: usize,
    peak_active_exchanges: usize,
    total_exchanges: u64,
    total_succeeded: u64,
    total_rejected_frame_budget: u64,
    total_rejected_kdf_budget: u64,
    total_rejected_deadline: u64,
    peak_frame_wire_bytes: usize,
    peak_cumulative_wire_bytes: usize,
    peak_rounds: usize,
    peak_scram_iterations: i32,
}

/// Server-scoped symmetric accountant for PostgreSQL authentication exchanges.
#[derive(Default)]
pub(crate) struct PgAuthExchangeTracker {
    state: Mutex<PgAuthExchangeState>,
}

impl PgAuthExchangeTracker {
    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> PgAuthExchangeSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PgAuthExchangeSnapshot {
            active_exchanges: state.active_exchanges,
            peak_active_exchanges: state.peak_active_exchanges,
            total_exchanges: state.total_exchanges,
            total_succeeded: state.total_succeeded,
            total_rejected_frame_budget: state.total_rejected_frame_budget,
            total_rejected_kdf_budget: state.total_rejected_kdf_budget,
            total_rejected_deadline: state.total_rejected_deadline,
            peak_frame_wire_bytes: state.peak_frame_wire_bytes,
            peak_cumulative_wire_bytes: state.peak_cumulative_wire_bytes,
            peak_rounds: state.peak_rounds,
            peak_scram_iterations: state.peak_scram_iterations,
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_peaks_for_test(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_active_exchanges = state.active_exchanges;
        state.total_exchanges = 0;
        state.total_succeeded = 0;
        state.total_rejected_frame_budget = 0;
        state.total_rejected_kdf_budget = 0;
        state.total_rejected_deadline = 0;
        state.peak_frame_wire_bytes = 0;
        state.peak_cumulative_wire_bytes = 0;
        state.peak_rounds = 0;
        state.peak_scram_iterations = 0;
    }

    fn begin_exchange(self: &Arc<Self>) -> AuthExchangeGuard {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_exchanges += 1;
            state.peak_active_exchanges =
                state.peak_active_exchanges.max(state.active_exchanges);
            state.total_exchanges = state.total_exchanges.saturating_add(1);
        }
        AuthExchangeGuard {
            tracker: Arc::clone(self),
        }
    }

    fn record_frame(&self, frame_wire_bytes: usize, cumulative_wire_bytes: usize, rounds: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_frame_wire_bytes = state.peak_frame_wire_bytes.max(frame_wire_bytes);
        state.peak_cumulative_wire_bytes = state
            .peak_cumulative_wire_bytes
            .max(cumulative_wire_bytes);
        state.peak_rounds = state.peak_rounds.max(rounds);
    }

    fn record_scram_iterations(&self, iterations: i32) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_scram_iterations = state.peak_scram_iterations.max(iterations);
    }

    fn record_succeeded(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_succeeded = state.total_succeeded.saturating_add(1);
    }

    fn record_frame_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_frame_budget = state.total_rejected_frame_budget.saturating_add(1);
    }

    fn record_kdf_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_kdf_budget = state.total_rejected_kdf_budget.saturating_add(1);
    }

    fn record_deadline_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_deadline = state.total_rejected_deadline.saturating_add(1);
    }
}

struct AuthExchangeGuard {
    tracker: Arc<PgAuthExchangeTracker>,
}

impl Drop for AuthExchangeGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_exchanges = state.active_exchanges.saturating_sub(1);
    }
}

/// Point-in-time snapshot of server-wide PostgreSQL connection admission phases,
/// active command concurrency, frontend SQL/parameter input sizes, and
/// Sync-bounded pipeline in-flight accounting.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgAdmissionInputSnapshot {
    pub(crate) active_unauthenticated_connections: usize,
    pub(crate) peak_unauthenticated_connections: usize,
    pub(crate) total_unauthenticated_accepted: u64,
    pub(crate) active_authenticated_connections: usize,
    pub(crate) peak_authenticated_connections: usize,
    pub(crate) total_authenticated_promoted: u64,
    pub(crate) active_executing_queries: usize,
    pub(crate) peak_active_executing_queries: usize,
    pub(crate) active_inflight_commands: usize,
    pub(crate) peak_inflight_commands: usize,
    pub(crate) active_inflight_bytes: usize,
    pub(crate) peak_inflight_bytes: usize,
    pub(crate) peak_conn_inflight_commands: usize,
    pub(crate) peak_conn_inflight_bytes: usize,
    pub(crate) peak_startup_packet_bytes: usize,
    pub(crate) peak_wire_message_bytes: usize,
    pub(crate) peak_sql_text_bytes: usize,
    pub(crate) peak_single_param_bytes: usize,
    pub(crate) peak_bind_total_param_bytes: usize,
    pub(crate) peak_bind_param_count: usize,
    pub(crate) total_startup_packets: u64,
    pub(crate) total_frontend_messages: u64,
    pub(crate) total_frontend_wire_bytes: u64,
    pub(crate) total_rejected_sql_text_budget: u64,
    pub(crate) total_rejected_single_param_budget: u64,
    pub(crate) total_rejected_bind_total_param_budget: u64,
    pub(crate) total_rejected_bind_param_count_budget: u64,
    pub(crate) total_rejected_pipeline_inflight_commands_budget: u64,
    pub(crate) total_rejected_pipeline_inflight_bytes_budget: u64,
    pub(crate) total_rejected_unauthenticated_connections_budget: u64,
    pub(crate) total_rejected_authenticated_connections_budget: u64,
    pub(crate) total_rejected_active_executing_queries_budget: u64,
}

#[derive(Default)]
struct PgAdmissionInputState {
    active_unauthenticated_connections: usize,
    peak_unauthenticated_connections: usize,
    total_unauthenticated_accepted: u64,
    active_authenticated_connections: usize,
    peak_authenticated_connections: usize,
    total_authenticated_promoted: u64,
    active_executing_queries: usize,
    peak_active_executing_queries: usize,
    active_inflight_commands: usize,
    peak_inflight_commands: usize,
    active_inflight_bytes: usize,
    peak_inflight_bytes: usize,
    peak_conn_inflight_commands: usize,
    peak_conn_inflight_bytes: usize,
    peak_startup_packet_bytes: usize,
    peak_wire_message_bytes: usize,
    peak_sql_text_bytes: usize,
    peak_single_param_bytes: usize,
    peak_bind_total_param_bytes: usize,
    peak_bind_param_count: usize,
    total_startup_packets: u64,
    total_frontend_messages: u64,
    total_frontend_wire_bytes: u64,
    total_rejected_sql_text_budget: u64,
    total_rejected_single_param_budget: u64,
    total_rejected_bind_total_param_budget: u64,
    total_rejected_bind_param_count_budget: u64,
    total_rejected_pipeline_inflight_commands_budget: u64,
    total_rejected_pipeline_inflight_bytes_budget: u64,
    total_rejected_unauthenticated_connections_budget: u64,
    total_rejected_authenticated_connections_budget: u64,
    total_rejected_active_executing_queries_budget: u64,
}

/// Server-scoped symmetric accountant for PostgreSQL connection admission
/// phases (unauthenticated vs authenticated), active execution concurrency,
/// frontend SQL/parameter input sizes, and Sync-bounded pipeline in-flight load.
#[derive(Default)]
pub(crate) struct PgAdmissionInputTracker {
    state: Mutex<PgAdmissionInputState>,
    #[cfg(test)]
    input_budget_override: Mutex<Option<PgInputBudget>>,
    #[cfg(test)]
    pipeline_budget_override: Mutex<Option<PgPipelineBudget>>,
    #[cfg(test)]
    service_budget_override: Mutex<Option<PgServiceBudget>>,
}

impl PgAdmissionInputTracker {
    pub(crate) fn input_budget(&self) -> PgInputBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .input_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgInputBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_input_budget_for_test(&self, budget: Option<PgInputBudget>) {
        *self
            .input_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn pipeline_budget(&self) -> PgPipelineBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .pipeline_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgPipelineBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_pipeline_budget_for_test(&self, budget: Option<PgPipelineBudget>) {
        *self
            .pipeline_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    pub(crate) fn service_budget(&self) -> PgServiceBudget {
        #[cfg(test)]
        if let Some(budget) = *self
            .service_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return budget;
        }
        PgServiceBudget::default()
    }

    #[cfg(test)]
    pub(crate) fn set_service_budget_for_test(&self, budget: Option<PgServiceBudget>) {
        *self
            .service_budget_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> PgAdmissionInputSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PgAdmissionInputSnapshot {
            active_unauthenticated_connections: state.active_unauthenticated_connections,
            peak_unauthenticated_connections: state.peak_unauthenticated_connections,
            total_unauthenticated_accepted: state.total_unauthenticated_accepted,
            active_authenticated_connections: state.active_authenticated_connections,
            peak_authenticated_connections: state.peak_authenticated_connections,
            total_authenticated_promoted: state.total_authenticated_promoted,
            active_executing_queries: state.active_executing_queries,
            peak_active_executing_queries: state.peak_active_executing_queries,
            active_inflight_commands: state.active_inflight_commands,
            peak_inflight_commands: state.peak_inflight_commands,
            active_inflight_bytes: state.active_inflight_bytes,
            peak_inflight_bytes: state.peak_inflight_bytes,
            peak_conn_inflight_commands: state.peak_conn_inflight_commands,
            peak_conn_inflight_bytes: state.peak_conn_inflight_bytes,
            peak_startup_packet_bytes: state.peak_startup_packet_bytes,
            peak_wire_message_bytes: state.peak_wire_message_bytes,
            peak_sql_text_bytes: state.peak_sql_text_bytes,
            peak_single_param_bytes: state.peak_single_param_bytes,
            peak_bind_total_param_bytes: state.peak_bind_total_param_bytes,
            peak_bind_param_count: state.peak_bind_param_count,
            total_startup_packets: state.total_startup_packets,
            total_frontend_messages: state.total_frontend_messages,
            total_frontend_wire_bytes: state.total_frontend_wire_bytes,
            total_rejected_sql_text_budget: state.total_rejected_sql_text_budget,
            total_rejected_single_param_budget: state.total_rejected_single_param_budget,
            total_rejected_bind_total_param_budget: state.total_rejected_bind_total_param_budget,
            total_rejected_bind_param_count_budget: state.total_rejected_bind_param_count_budget,
            total_rejected_pipeline_inflight_commands_budget: state
                .total_rejected_pipeline_inflight_commands_budget,
            total_rejected_pipeline_inflight_bytes_budget: state
                .total_rejected_pipeline_inflight_bytes_budget,
            total_rejected_unauthenticated_connections_budget: state
                .total_rejected_unauthenticated_connections_budget,
            total_rejected_authenticated_connections_budget: state
                .total_rejected_authenticated_connections_budget,
            total_rejected_active_executing_queries_budget: state
                .total_rejected_active_executing_queries_budget,
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_peaks_for_test(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_unauthenticated_connections = state.active_unauthenticated_connections;
        state.total_unauthenticated_accepted = 0;
        state.peak_authenticated_connections = state.active_authenticated_connections;
        state.total_authenticated_promoted = 0;
        state.peak_active_executing_queries = state.active_executing_queries;
        state.peak_inflight_commands = state.active_inflight_commands;
        state.peak_inflight_bytes = state.active_inflight_bytes;
        state.peak_conn_inflight_commands = 0;
        state.peak_conn_inflight_bytes = 0;
        state.peak_startup_packet_bytes = 0;
        state.peak_wire_message_bytes = 0;
        state.peak_sql_text_bytes = 0;
        state.peak_single_param_bytes = 0;
        state.peak_bind_total_param_bytes = 0;
        state.peak_bind_param_count = 0;
        state.total_startup_packets = 0;
        state.total_frontend_messages = 0;
        state.total_frontend_wire_bytes = 0;
        state.total_rejected_sql_text_budget = 0;
        state.total_rejected_single_param_budget = 0;
        state.total_rejected_bind_total_param_budget = 0;
        state.total_rejected_bind_param_count_budget = 0;
        state.total_rejected_pipeline_inflight_commands_budget = 0;
        state.total_rejected_pipeline_inflight_bytes_budget = 0;
        state.total_rejected_unauthenticated_connections_budget = 0;
        state.total_rejected_authenticated_connections_budget = 0;
        state.total_rejected_active_executing_queries_budget = 0;
    }

    fn try_admit_unauthenticated(self: &Arc<Self>) -> Option<ConnectionAdmissionGuard> {
        let max_unauthenticated = self.service_budget().max_unauthenticated_connections;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active_unauthenticated_connections >= max_unauthenticated {
                state.total_rejected_unauthenticated_connections_budget = state
                    .total_rejected_unauthenticated_connections_budget
                    .saturating_add(1);
                return None;
            }
            state.active_unauthenticated_connections += 1;
            state.peak_unauthenticated_connections = state
                .peak_unauthenticated_connections
                .max(state.active_unauthenticated_connections);
            state.total_unauthenticated_accepted =
                state.total_unauthenticated_accepted.saturating_add(1);
        }
        Some(ConnectionAdmissionGuard {
            tracker: Arc::clone(self),
            phase: AdmissionPhase::Unauthenticated,
        })
    }

    fn try_enter_query(self: &Arc<Self>) -> Option<ActiveQueryExecutionGuard> {
        let max_executing = self.service_budget().max_active_executing_queries;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active_executing_queries >= max_executing {
                state.total_rejected_active_executing_queries_budget = state
                    .total_rejected_active_executing_queries_budget
                    .saturating_add(1);
                return None;
            }
            state.active_executing_queries += 1;
            state.peak_active_executing_queries = state
                .peak_active_executing_queries
                .max(state.active_executing_queries);
        }
        Some(ActiveQueryExecutionGuard {
            tracker: Arc::clone(self),
        })
    }

    fn record_startup_packet(&self, packet_bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_startup_packets = state.total_startup_packets.saturating_add(1);
        state.peak_startup_packet_bytes = state.peak_startup_packet_bytes.max(packet_bytes);
    }

    fn record_frontend_frame(&self, wire_bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_frontend_messages = state.total_frontend_messages.saturating_add(1);
        state.total_frontend_wire_bytes = state
            .total_frontend_wire_bytes
            .saturating_add(wire_bytes as u64);
        state.peak_wire_message_bytes = state.peak_wire_message_bytes.max(wire_bytes);
    }

    pub(crate) fn record_sql_text_bytes(&self, sql_bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_sql_text_bytes = state.peak_sql_text_bytes.max(sql_bytes);
    }

    pub(crate) fn record_bind_params(
        &self,
        param_count: usize,
        max_single_param_bytes: usize,
        total_param_bytes: usize,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.peak_bind_param_count = state.peak_bind_param_count.max(param_count);
        state.peak_single_param_bytes = state.peak_single_param_bytes.max(max_single_param_bytes);
        state.peak_bind_total_param_bytes =
            state.peak_bind_total_param_bytes.max(total_param_bytes);
    }

    pub(crate) fn record_sql_text_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_sql_text_budget =
            state.total_rejected_sql_text_budget.saturating_add(1);
    }

    pub(crate) fn record_single_param_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_single_param_budget =
            state.total_rejected_single_param_budget.saturating_add(1);
    }

    pub(crate) fn record_bind_total_param_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_bind_total_param_budget = state
            .total_rejected_bind_total_param_budget
            .saturating_add(1);
    }

    pub(crate) fn record_bind_param_count_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_bind_param_count_budget = state
            .total_rejected_bind_param_count_budget
            .saturating_add(1);
    }

    pub(crate) fn record_pipeline_inflight_commands_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_pipeline_inflight_commands_budget = state
            .total_rejected_pipeline_inflight_commands_budget
            .saturating_add(1);
    }

    pub(crate) fn record_pipeline_inflight_bytes_budget_rejection(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_rejected_pipeline_inflight_bytes_budget = state
            .total_rejected_pipeline_inflight_bytes_budget
            .saturating_add(1);
    }

    fn record_pipeline_budget_rejection(&self, rejection: PipelineBudgetRejection) {
        match rejection {
            PipelineBudgetRejection::Commands => {
                self.record_pipeline_inflight_commands_budget_rejection();
            }
            PipelineBudgetRejection::Bytes => {
                self.record_pipeline_inflight_bytes_budget_rejection();
            }
        }
    }
}

struct ActiveQueryExecutionGuard {
    tracker: Arc<PgAdmissionInputTracker>,
}

impl Drop for ActiveQueryExecutionGuard {
    fn drop(&mut self) {
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(state.active_executing_queries > 0);
        state.active_executing_queries = state.active_executing_queries.saturating_sub(1);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdmissionPhase {
    Unauthenticated,
    Authenticated,
    Released,
}

struct ConnectionAdmissionGuard {
    tracker: Arc<PgAdmissionInputTracker>,
    phase: AdmissionPhase,
}

impl ConnectionAdmissionGuard {
    fn try_promote_to_authenticated(&mut self) -> bool {
        if self.phase != AdmissionPhase::Unauthenticated {
            return false;
        }
        let max_authenticated = self.tracker.service_budget().max_authenticated_connections;
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active_authenticated_connections >= max_authenticated {
            state.total_rejected_authenticated_connections_budget = state
                .total_rejected_authenticated_connections_budget
                .saturating_add(1);
            return false;
        }
        debug_assert!(state.active_unauthenticated_connections > 0);
        state.active_unauthenticated_connections =
            state.active_unauthenticated_connections.saturating_sub(1);
        state.active_authenticated_connections += 1;
        state.peak_authenticated_connections = state
            .peak_authenticated_connections
            .max(state.active_authenticated_connections);
        state.total_authenticated_promoted = state.total_authenticated_promoted.saturating_add(1);
        self.phase = AdmissionPhase::Authenticated;
        true
    }

    fn release(&mut self) {
        let previous = std::mem::replace(&mut self.phase, AdmissionPhase::Released);
        match previous {
            AdmissionPhase::Unauthenticated => {
                let mut state = self
                    .tracker
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                debug_assert!(state.active_unauthenticated_connections > 0);
                state.active_unauthenticated_connections =
                    state.active_unauthenticated_connections.saturating_sub(1);
            }
            AdmissionPhase::Authenticated => {
                let mut state = self
                    .tracker
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                debug_assert!(state.active_authenticated_connections > 0);
                state.active_authenticated_connections =
                    state.active_authenticated_connections.saturating_sub(1);
            }
            AdmissionPhase::Released => {}
        }
    }
}

impl Drop for ConnectionAdmissionGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipelineBudgetRejection {
    Commands,
    Bytes,
}

impl PipelineBudgetRejection {
    fn message(self) -> &'static str {
        match self {
            Self::Commands => "pipeline in-flight command count exceeds maximum budget",
            Self::Bytes => "pipeline in-flight byte volume exceeds maximum budget",
        }
    }
}

struct ConnInflightGuard {
    tracker: Arc<PgAdmissionInputTracker>,
    commands: usize,
    bytes: usize,
}

impl ConnInflightGuard {
    fn new(tracker: Arc<PgAdmissionInputTracker>) -> Self {
        Self {
            tracker,
            commands: 0,
            bytes: 0,
        }
    }

    fn check_pipeline_budget(
        &self,
        wire_bytes: usize,
        reserve_sync: bool,
    ) -> Result<(), PipelineBudgetRejection> {
        let budget = self.tracker.pipeline_budget();
        let reserved_cmds = usize::from(reserve_sync) * PG_PIPELINE_SYNC_WIRE_COMMANDS;
        let reserved_bytes = usize::from(reserve_sync) * PG_PIPELINE_SYNC_WIRE_BYTES;
        let next_cmds = self
            .commands
            .saturating_add(1)
            .saturating_add(reserved_cmds);
        if next_cmds > budget.max_pipeline_inflight_commands {
            return Err(PipelineBudgetRejection::Commands);
        }
        let next_bytes = self
            .bytes
            .saturating_add(wire_bytes)
            .saturating_add(reserved_bytes);
        if next_bytes > budget.max_pipeline_inflight_bytes {
            return Err(PipelineBudgetRejection::Bytes);
        }
        Ok(())
    }

    fn add_message(&mut self, wire_bytes: usize) {
        self.commands = self.commands.saturating_add(1);
        self.bytes = self.bytes.saturating_add(wire_bytes);
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_inflight_commands = state.active_inflight_commands.saturating_add(1);
        state.active_inflight_bytes = state.active_inflight_bytes.saturating_add(wire_bytes);
        state.peak_inflight_commands = state
            .peak_inflight_commands
            .max(state.active_inflight_commands);
        state.peak_inflight_bytes = state.peak_inflight_bytes.max(state.active_inflight_bytes);
        state.peak_conn_inflight_commands = state.peak_conn_inflight_commands.max(self.commands);
        state.peak_conn_inflight_bytes = state.peak_conn_inflight_bytes.max(self.bytes);
    }

    fn clear(&mut self) {
        if self.commands == 0 && self.bytes == 0 {
            return;
        }
        let commands = std::mem::take(&mut self.commands);
        let bytes = std::mem::take(&mut self.bytes);
        let mut state = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_inflight_commands = state.active_inflight_commands.saturating_sub(commands);
        state.active_inflight_bytes = state.active_inflight_bytes.saturating_sub(bytes);
    }
}

impl Drop for ConnInflightGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FrontendPhase {
    Sasl,
    Ready,
}

enum CopyBlockOutcome {
    NotApplicable,
    Handled,
    Terminate,
}

/// Returns whether `secret_len` is permitted by PostgreSQL protocol `protocol_version`.
/// Protocol 3.0 fixes the cancel secret at 4 bytes; protocol 3.2 allows an opaque
/// 4..=256 byte secret (this server defaults to 32 bytes, not as the only valid length).
pub(crate) fn is_valid_cancel_secret_len(protocol_version: u32, secret_len: usize) -> bool {
    if protocol_version < PROTOCOL_VERSION {
        secret_len == MIN_CANCEL_SECRET_LEN
    } else {
        (MIN_CANCEL_SECRET_LEN..=MAX_CANCEL_SECRET_LEN).contains(&secret_len)
    }
}

// The target backend's startup version determines the server's default cancellation
// secret length; CancelRequest itself carries no protocol version.
fn cancel_key_length(protocol_version: u32) -> usize {
    if protocol_version < PROTOCOL_VERSION {
        MIN_CANCEL_SECRET_LEN
    } else {
        DEFAULT_CANCEL_SECRET_LEN_32
    }
}

struct Active {
    connection_id: u64,
    protocol_version: u32,
    key: Vec<u8>,
    context: Arc<dyn TiDBContext>,
    // Cancellation is accepted only during a command. An idle cancellation
    // must not poison the next command in the canonical context.
    executing: bool,
    generation: u64,
    catalog_cancel: Arc<CancellationToken>,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.key.fill(0);
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct PgAfterQueryBarrierEvent {
    pub(crate) pid: u32,
    pub(crate) generation: u64,
}

#[cfg(test)]
struct PgAfterQueryBarrierState {
    target_pid: Option<u32>,
    min_generation: Option<u64>,
    entered: std::sync::mpsc::SyncSender<PgAfterQueryBarrierEvent>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static PG_AFTER_QUERY_BARRIER: Mutex<Option<PgAfterQueryBarrierState>> = Mutex::new(None);

#[cfg(test)]
pub(crate) struct PgAfterQueryBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for PgAfterQueryBarrierGuard {
    fn drop(&mut self) {
        let mut slot = PG_AFTER_QUERY_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
}

/// Install a deterministic one-shot barrier immediately after `PgService::with_query`
/// exits its `Completion` guard (`executing` has returned to `false` and
/// `finish_query_cancellation` has run), before the response frames for Simple `Q`
/// or the following `Sync` in Extended protocol are sent to the client.
#[cfg(test)]
pub(crate) fn install_after_query_barrier(
    target_pid: Option<u32>,
    min_generation: Option<u64>,
) -> (
    PgAfterQueryBarrierGuard,
    std::sync::mpsc::Receiver<PgAfterQueryBarrierEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = PG_AFTER_QUERY_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(PgAfterQueryBarrierState {
        target_pid,
        min_generation,
        entered: entered_tx,
        release: release_rx,
    });
    (
        PgAfterQueryBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
fn maybe_pause_after_query_barrier(pid: u32, generation: u64, stopped: &AtomicBool) {
    let pending = {
        let mut slot = PG_AFTER_QUERY_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.target_pid.is_none_or(|expected| expected == pid)
                && state
                    .min_generation
                    .is_none_or(|min_gen| generation >= min_gen)
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let _ = state
            .entered
            .send(PgAfterQueryBarrierEvent { pid, generation });
        loop {
            if stopped.load(Ordering::Acquire) {
                break;
            }
            match state.release.recv_timeout(Duration::from_millis(5)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct PgAuthCompleteBarrierEvent {
    pub(crate) connection_id: u64,
    pub(crate) pid: u32,
}

#[cfg(test)]
struct PgAuthCompleteBarrierState {
    target_pid: Option<u32>,
    wake_on_stop: bool,
    entered: std::sync::mpsc::SyncSender<PgAuthCompleteBarrierEvent>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static PG_AUTH_COMPLETE_BARRIER: Mutex<Option<PgAuthCompleteBarrierState>> = Mutex::new(None);

#[cfg(test)]
pub(crate) struct PgAuthCompleteBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for PgAuthCompleteBarrierGuard {
    fn drop(&mut self) {
        let mut slot = PG_AUTH_COMPLETE_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
}

/// Install a deterministic one-shot barrier inside `PgService::negotiate`
/// immediately after startup authentication and cancel-secret generation
/// succeed, right before registering the backend in `PgService::active` and
/// emitting `AuthenticationOk` / `BackendKeyData` / `ReadyForQuery`.
#[cfg(test)]
pub(crate) fn install_auth_complete_barrier(
    target_pid: Option<u32>,
    wake_on_stop: bool,
) -> (
    PgAuthCompleteBarrierGuard,
    std::sync::mpsc::Receiver<PgAuthCompleteBarrierEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = PG_AUTH_COMPLETE_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(PgAuthCompleteBarrierState {
        target_pid,
        wake_on_stop,
        entered: entered_tx,
        release: release_rx,
    });
    (
        PgAuthCompleteBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
fn maybe_pause_auth_complete_barrier(connection_id: u64, pid: u32, stopped: &AtomicBool) {
    let pending = {
        let mut slot = PG_AUTH_COMPLETE_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot
            .as_ref()
            .is_some_and(|state| state.target_pid.is_none_or(|expected| expected == pid));
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let _ = state
            .entered
            .send(PgAuthCompleteBarrierEvent { connection_id, pid });
        loop {
            if state.wake_on_stop && stopped.load(Ordering::Acquire) {
                break;
            }
            match state.release.recv_timeout(Duration::from_millis(5)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}
#[derive(Default)]
struct PgLifecycleCounters {
    open_contexts: usize,
    peak_open_contexts: usize,
    allocated_connection_ids: usize,
    peak_allocated_connection_ids: usize,
    spawned_workers: usize,
    running_workers: usize,
    peak_running_workers: usize,
    completed_workers: usize,
    joined_workers: usize,
    reaped_workers: usize,
    peak_tracked_workers: usize,
    peak_pending_join_workers: usize,
}

struct WorkerCleanupGuard {
    owner: Arc<PgService>,
    domain: Arc<dyn ConnectionDomain>,
    id: u64,
}

impl Drop for WorkerCleanupGuard {
    fn drop(&mut self) {
        self.owner
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
        self.domain.release_connection_id(self.id);
        self.owner.record_worker_exited();
    }
}

#[cfg(test)]
pub(crate) struct PgPauseWorkerReapGuard<'a> {
    service: &'a PgService,
}

#[cfg(test)]
impl Drop for PgPauseWorkerReapGuard<'_> {
    fn drop(&mut self) {
        self.service
            .pause_worker_reap
            .store(false, Ordering::Release);
    }
}

/// Point-in-time snapshot of server-wide PostgreSQL connection lifecycle resources.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgLifecycleResourceSnapshot {
    pub(crate) active: usize,
    pub(crate) sockets: usize,
    pub(crate) workers: usize,
    pub(crate) workers_capacity: usize,
    pub(crate) running_workers: usize,
    pub(crate) peak_running_workers: usize,
    pub(crate) finished_worker_handles: usize,
    pub(crate) pending_join_workers: usize,
    pub(crate) peak_pending_join_workers: usize,
    pub(crate) peak_tracked_workers: usize,
    pub(crate) spawned_workers: usize,
    pub(crate) completed_workers: usize,
    pub(crate) joined_workers: usize,
    pub(crate) reaped_workers: usize,
    pub(crate) open_contexts: usize,
    pub(crate) peak_open_contexts: usize,
    pub(crate) allocated_connection_ids: usize,
    pub(crate) peak_allocated_connection_ids: usize,
    pub(crate) objects: crate::pg_extended::PgObjectAccountingSnapshot,
    pub(crate) admission: PgAdmissionInputSnapshot,
    pub(crate) auth: PgAuthExchangeSnapshot,
}

#[derive(Default)]
pub struct PgService {
    startup_epoch_micros: u128,
    startup_total_deadline: Duration,
    auth_total_deadline: Duration,
    stopped: AtomicBool,
    close_lock: Mutex<()>,
    accept: Mutex<Option<JoinHandle<()>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    sockets: Mutex<HashMap<u64, PgShutdown>>,
    pending_contexts: Mutex<HashMap<u64, Arc<dyn TiDBContext>>>,
    active: Mutex<HashMap<u32, Active>>,
    copy_in_tracker: Arc<crate::pg_copy::CopyInResourceTracker>,
    copy_out_tracker: Arc<crate::pg_copy::CopyOutResourceTracker>,
    object_tracker: Arc<crate::pg_extended::PgObjectResourceTracker>,
    result_tracker: Arc<crate::pg_result::PgResultMaterializationTracker>,
    admission_tracker: Arc<PgAdmissionInputTracker>,
    auth_tracker: Arc<PgAuthExchangeTracker>,
    lifecycle_counters: Mutex<PgLifecycleCounters>,
    #[cfg(test)]
    pause_worker_reap: AtomicBool,
    #[cfg(test)]
    pub(crate) scram_signature_probe:
        Mutex<Option<crate::pg_client_integration_test::ScramSignatureProbe>>,
    #[cfg(test)]
    cancel_key_len_32_override: Mutex<Option<usize>>,
    #[cfg(test)]
    startup_total_deadline_override: Mutex<Option<Duration>>,
    #[cfg(test)]
    auth_total_deadline_override: Mutex<Option<Duration>>,
    #[cfg(test)]
    cancel_secret_random_failures: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    cancel_secret_random_calls: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    query_enter_barriers:
        Mutex<HashMap<u32, (std::sync::mpsc::SyncSender<u64>, std::sync::mpsc::Receiver<()>)>>,
    #[cfg(test)]
    auth_promotion_barrier: Mutex<Option<Arc<std::sync::Barrier>>>,
    #[cfg(test)]
    socket_sndbuf_override: Mutex<Option<usize>>,
}
impl PgService {
    pub(crate) fn startup_total_deadline(&self) -> Duration {
        #[cfg(test)]
        if let Some(override_deadline) = *self
            .startup_total_deadline_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return override_deadline;
        }
        if self.startup_total_deadline.is_zero() {
            PG_STARTUP_TOTAL_DEADLINE
        } else {
            self.startup_total_deadline
        }
    }

    #[cfg(test)]
    pub(crate) fn set_startup_total_deadline_for_test(&self, deadline: Option<Duration>) {
        *self
            .startup_total_deadline_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = deadline;
    }

    pub(crate) fn auth_total_deadline(&self) -> Duration {
        #[cfg(test)]
        if let Some(override_deadline) = *self
            .auth_total_deadline_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return override_deadline;
        }
        if self.auth_total_deadline.is_zero() {
            PG_AUTH_TOTAL_DEADLINE
        } else {
            self.auth_total_deadline
        }
    }

    #[cfg(test)]
    pub(crate) fn set_auth_total_deadline_for_test(&self, deadline: Option<Duration>) {
        *self
            .auth_total_deadline_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = deadline;
    }

    pub(crate) fn input_budget(&self) -> PgInputBudget {
        self.admission_tracker.input_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_input_budget_for_test(&self, budget: Option<PgInputBudget>) {
        self.admission_tracker.set_input_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn pipeline_budget(&self) -> PgPipelineBudget {
        self.admission_tracker.pipeline_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_pipeline_budget_for_test(&self, budget: Option<PgPipelineBudget>) {
        self.admission_tracker.set_pipeline_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn statement_budget(&self) -> crate::pg_extended::PgStatementBudget {
        self.object_tracker.statement_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_statement_budget_for_test(
        &self,
        budget: Option<crate::pg_extended::PgStatementBudget>,
    ) {
        self.object_tracker.set_statement_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn portal_budget(&self) -> crate::pg_extended::PgPortalBudget {
        self.object_tracker.portal_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_portal_budget_for_test(
        &self,
        budget: Option<crate::pg_extended::PgPortalBudget>,
    ) {
        self.object_tracker.set_portal_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn service_budget(&self) -> PgServiceBudget {
        self.admission_tracker.service_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_service_budget_for_test(&self, budget: Option<PgServiceBudget>) {
        self.admission_tracker.set_service_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn global_object_budget(&self) -> crate::pg_extended::PgGlobalObjectBudget {
        self.object_tracker.global_object_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_global_object_budget_for_test(
        &self,
        budget: Option<crate::pg_extended::PgGlobalObjectBudget>,
    ) {
        self.object_tracker
            .set_global_object_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn output_bounds_budget(&self) -> crate::pg_result::PgOutputBoundsBudget {
        self.result_tracker.output_bounds_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_output_bounds_budget_for_test(
        &self,
        budget: Option<crate::pg_result::PgOutputBoundsBudget>,
    ) {
        self.result_tracker.set_output_bounds_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn cumulative_output_budget(&self) -> crate::pg_result::PgCumulativeOutputBudget {
        self.result_tracker.cumulative_output_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_cumulative_output_budget_for_test(
        &self,
        budget: Option<crate::pg_result::PgCumulativeOutputBudget>,
    ) {
        self.result_tracker
            .set_cumulative_output_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn pending_send_budget(&self) -> crate::pg_result::PgPendingSendBudget {
        self.result_tracker.pending_send_budget()
    }

    #[cfg(test)]
    pub(crate) fn set_pending_send_budget_for_test(
        &self,
        budget: Option<crate::pg_result::PgPendingSendBudget>,
    ) {
        self.result_tracker.set_pending_send_budget_for_test(budget);
    }

    #[allow(dead_code)]
    pub(crate) fn total_send_deadline(&self) -> Duration {
        self.result_tracker.total_send_deadline()
    }

    #[cfg(test)]
    pub(crate) fn set_total_send_deadline_for_test(&self, deadline: Option<Duration>) {
        self.result_tracker
            .set_total_send_deadline_for_test(deadline);
    }

    #[cfg(test)]
    pub(crate) fn install_query_enter_barrier_for_test(
        &self,
        pid: u32,
    ) -> (
        std::sync::mpsc::Receiver<u64>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        self.query_enter_barriers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid, (entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    #[cfg(test)]
    pub(crate) fn clear_query_enter_barriers_for_test(&self) {
        self.query_enter_barriers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    #[cfg(test)]
    pub(crate) fn set_auth_promotion_barrier_for_test(
        &self,
        barrier: Option<Arc<std::sync::Barrier>>,
    ) {
        *self
            .auth_promotion_barrier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = barrier;
    }

    #[cfg(test)]
    pub(crate) fn set_cancel_key_len_32_for_test(&self, len: Option<usize>) {
        *self.cancel_key_len_32_override.lock().unwrap() = len;
    }

    #[cfg(test)]
    pub(crate) fn set_cancel_secret_random_failures_for_test(&self, failures: usize) {
        self.cancel_secret_random_failures
            .store(failures, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn cancel_secret_random_calls_for_test(&self) -> usize {
        self.cancel_secret_random_calls.load(Ordering::Acquire)
    }

    fn fill_cancel_secret(&self, dst: &mut [u8]) -> io::Result<()> {
        #[cfg(test)]
        {
            self.cancel_secret_random_calls
                .fetch_add(1, Ordering::AcqRel);
            if self
                .cancel_secret_random_failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(invalid("secure random unavailable"));
            }
        }
        rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(dst)
            .map_err(|_| invalid("secure random unavailable"))
    }

    fn resolve_cancel_key_length(&self, protocol_version: u32) -> usize {
        #[cfg(test)]
        if protocol_version >= PROTOCOL_VERSION
            && let Some(len) = *self.cancel_key_len_32_override.lock().unwrap()
        {
            return len;
        }
        cancel_key_length(protocol_version)
    }
    fn record_connection_id_acquired(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.allocated_connection_ids += 1;
        counters.peak_allocated_connection_ids = counters
            .peak_allocated_connection_ids
            .max(counters.allocated_connection_ids);
    }

    fn record_connection_id_released(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.allocated_connection_ids = counters.allocated_connection_ids.saturating_sub(1);
    }

    fn record_context_opened(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.open_contexts += 1;
        counters.peak_open_contexts = counters.peak_open_contexts.max(counters.open_contexts);
    }

    fn record_context_closed(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.open_contexts = counters.open_contexts.saturating_sub(1);
    }

    fn record_worker_spawned(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.spawned_workers += 1;
        counters.running_workers += 1;
        counters.peak_running_workers = counters
            .peak_running_workers
            .max(counters.running_workers);
    }

    fn record_worker_spawn_failed(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.spawned_workers = counters.spawned_workers.saturating_sub(1);
        counters.running_workers = counters.running_workers.saturating_sub(1);
    }

    fn record_tracked_workers_len(&self, tracked_len: usize) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.peak_tracked_workers = counters.peak_tracked_workers.max(tracked_len);
    }

    fn record_worker_exited(&self) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.allocated_connection_ids = counters.allocated_connection_ids.saturating_sub(1);
        counters.running_workers = counters.running_workers.saturating_sub(1);
        counters.completed_workers += 1;
        let pending_join = counters
            .completed_workers
            .saturating_sub(counters.joined_workers);
        counters.peak_pending_join_workers = counters.peak_pending_join_workers.max(pending_join);
    }

    fn record_workers_joined(&self, count: usize, via_reaper: bool) {
        let mut counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counters.joined_workers += count;
        if via_reaper {
            counters.reaped_workers += count;
        }
    }

    #[cfg(test)]
    pub(crate) fn pause_worker_reap_for_test(&self) -> PgPauseWorkerReapGuard<'_> {
        self.pause_worker_reap.store(true, Ordering::Release);
        PgPauseWorkerReapGuard { service: self }
    }

    #[cfg(test)]
    pub(crate) fn resource_counts(&self) -> (usize, usize, usize) {
        (
            self.active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            self.sockets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            self.workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
        )
    }

    #[cfg(test)]
    pub(crate) fn object_accounting_snapshot(
        &self,
    ) -> crate::pg_extended::PgObjectAccountingSnapshot {
        self.object_tracker.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn reset_object_accounting_peaks_for_test(&self) {
        self.object_tracker.reset_peaks_for_test();
    }

    #[cfg(test)]
    pub(crate) fn admission_input_snapshot(&self) -> PgAdmissionInputSnapshot {
        self.admission_tracker.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn reset_admission_input_peaks_for_test(&self) {
        self.admission_tracker.reset_peaks_for_test();
    }

    #[cfg(test)]
    pub(crate) fn auth_exchange_snapshot(&self) -> PgAuthExchangeSnapshot {
        self.auth_tracker.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn reset_auth_exchange_peaks_for_test(&self) {
        self.auth_tracker.reset_peaks_for_test();
    }

    #[cfg(test)]
    pub(crate) fn result_materialization_snapshot(
        &self,
    ) -> crate::pg_result::PgResultMaterializationSnapshot {
        self.result_tracker.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn reset_result_materialization_peaks_for_test(&self) {
        self.result_tracker.reset_peaks_for_test();
    }

    #[cfg(test)]
    pub(crate) fn set_record_result_stage_samples_for_test(&self, enabled: bool) {
        self.result_tracker
            .set_record_stage_samples_for_test(enabled);
    }

    #[cfg(test)]
    pub(crate) fn take_result_stage_samples_for_test(
        &self,
    ) -> Vec<crate::pg_result::PgQueryStageSample> {
        self.result_tracker.take_stage_samples_for_test()
    }

    #[cfg(test)]
    pub(crate) fn set_socket_sndbuf_for_test(&self, bytes: Option<usize>) {
        *self
            .socket_sndbuf_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = bytes;
    }

    #[cfg(test)]
    pub(crate) fn lifecycle_resource_snapshot(&self) -> PgLifecycleResourceSnapshot {
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let sockets = self
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let (workers, workers_capacity, finished_worker_handles) = {
            let workers = self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let finished = workers.iter().filter(|handle| handle.is_finished()).count();
            (workers.len(), workers.capacity(), finished)
        };
        let counters = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending_join_workers = counters
            .completed_workers
            .saturating_sub(counters.joined_workers);
        PgLifecycleResourceSnapshot {
            active,
            sockets,
            workers,
            workers_capacity,
            running_workers: counters.running_workers,
            peak_running_workers: counters.peak_running_workers,
            finished_worker_handles,
            pending_join_workers,
            peak_pending_join_workers: counters.peak_pending_join_workers,
            peak_tracked_workers: counters.peak_tracked_workers,
            spawned_workers: counters.spawned_workers,
            completed_workers: counters.completed_workers,
            joined_workers: counters.joined_workers,
            reaped_workers: counters.reaped_workers,
            open_contexts: counters.open_contexts,
            peak_open_contexts: counters.peak_open_contexts,
            allocated_connection_ids: counters.allocated_connection_ids,
            peak_allocated_connection_ids: counters.peak_allocated_connection_ids,
            objects: self.object_tracker.snapshot(),
            admission: self.admission_tracker.snapshot(),
            auth: self.auth_tracker.snapshot(),
        }
    }

    #[cfg(test)]
    pub(crate) fn copy_in_accounting_snapshot(&self) -> crate::pg_copy::CopyInAccountingSnapshot {
        self.copy_in_tracker.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn install_copy_in_budget_for_test(
        &self,
        budget: crate::pg_copy::CopyInBudget,
    ) -> crate::pg_copy::CopyInBudgetGuard {
        self.copy_in_tracker.install_budget_for_test(budget)
    }

    #[cfg(test)]
    pub(crate) fn reset_copy_in_peaks_for_test(&self) {
        self.copy_in_tracker.reset_peaks_for_test();
    }

    #[cfg(test)]
    pub(crate) fn copy_out_accounting_snapshot(&self) -> crate::pg_copy::CopyOutAccountingSnapshot {
        self.copy_out_tracker.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn install_copy_out_budget_for_test(
        &self,
        budget: crate::pg_copy::CopyOutBudget,
    ) -> crate::pg_copy::CopyOutBudgetGuard {
        self.copy_out_tracker.install_budget_for_test(budget)
    }

    #[cfg(test)]
    pub(crate) fn reset_copy_out_peaks_for_test(&self) {
        self.copy_out_tracker.reset_peaks_for_test();
    }

    #[cfg(test)]
    pub(crate) fn is_stopped_for_test(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn pending_contexts_count_for_test(&self) -> usize {
        self.pending_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    pub(crate) fn executing_for_test(&self, pid: u32) -> bool {
        self.active
            .lock()
            .unwrap()
            .get(&pid)
            .is_some_and(|entry| entry.executing)
    }

    #[cfg(test)]
    pub(crate) fn execution_generation_for_test(&self, pid: u32) -> Option<u64> {
        self.active
            .lock()
            .unwrap()
            .get(&pid)
            .map(|entry| entry.generation)
    }

    #[cfg(test)]
    pub(crate) fn catalog_cancel_token_for_test(&self, pid: u32) -> Option<Arc<CancellationToken>> {
        self.active
            .lock()
            .unwrap()
            .get(&pid)
            .map(|entry| entry.catalog_cancel.clone())
    }

    #[cfg(test)]
    pub(crate) fn active_connection_id_for_test(&self, pid: u32) -> Option<u64> {
        self.active
            .lock()
            .unwrap()
            .get(&pid)
            .map(|entry| entry.connection_id)
    }

    #[cfg(test)]
    pub(crate) fn active_sql_killer_signal_for_test(&self, pid: u32) -> Option<u32> {
        self.active
            .lock()
            .unwrap()
            .get(&pid)
            .and_then(|entry| entry.context.sql_killer_for_test())
            .map(|killer| killer.GetKillSignal())
    }
    #[cfg(test)]
    pub(crate) fn result_events_for_test(&self, pid: u32) -> Vec<String> {
        let context = self
            .active
            .lock()
            .unwrap()
            .get(&pid)
            .unwrap()
            .context
            .clone();
        context.result_events_for_test()
    }

    pub fn start(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
    ) -> io::Result<Arc<Self>> {
        Self::start_with_tls(listener, driver, domain, require_secure_transport, || None)
    }

    pub(crate) fn start_with_tls(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
        tls_config: impl Fn() -> Option<Arc<rustls::ServerConfig>> + Send + 'static,
    ) -> io::Result<Arc<Self>> {
        Self::start_with_deadlines(
            listener,
            driver,
            domain,
            require_secure_transport,
            tls_config,
            PG_STARTUP_TOTAL_DEADLINE,
            PG_STARTUP_TOTAL_DEADLINE,
        )
    }

    pub(crate) fn start_with_tls_deadline(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
        tls_config: impl Fn() -> Option<Arc<rustls::ServerConfig>> + Send + 'static,
        handshake_timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        Self::start_with_deadlines(
            listener,
            driver,
            domain,
            require_secure_transport,
            tls_config,
            handshake_timeout,
            PG_STARTUP_TOTAL_DEADLINE,
        )
    }

    pub(crate) fn start_with_deadlines(
        listener: TcpListener,
        driver: Arc<dyn SessionDriver>,
        domain: Arc<dyn ConnectionDomain>,
        require_secure_transport: bool,
        tls_config: impl Fn() -> Option<Arc<rustls::ServerConfig>> + Send + 'static,
        handshake_timeout: Duration,
        startup_total_deadline: Duration,
    ) -> io::Result<Arc<Self>> {
        listener.set_nonblocking(true)?;
        let service = Arc::new(Self {
            startup_epoch_micros: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_micros(),
            startup_total_deadline,
            ..Self::default()
        });
        let owner = service.clone();
        let worker = thread::Builder::new()
            .name("astersql-pg-accept".into())
            .spawn(move || {
                while !owner.stopped.load(Ordering::Acquire) {
                    owner.reap_finished_workers();
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if owner.stopped.load(Ordering::Acquire) {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                break;
                            }
                            let Some(admission) =
                                owner.admission_tracker.try_admit_unauthenticated()
                            else {
                                let mut stream = stream;
                                let _ = stream.set_nonblocking(true);
                                let _ = write_error(
                                    &mut stream,
                                    "FATAL",
                                    "53300",
                                    "too many unauthenticated connections",
                                );
                                let mut scratch = [0u8; 512];
                                let mut drained = 0usize;
                                while drained < 4096 {
                                    match stream.read(&mut scratch) {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => drained += n,
                                    }
                                }
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                continue;
                            };
                            let accepted = Instant::now();
                            let startup_total_deadline = owner.startup_total_deadline();
                            let startup_deadline = accepted + startup_total_deadline;
                            let id = domain.next_connection_id();
                            owner.record_connection_id_acquired();
                            let Ok(control) = PgShutdown::new(&stream) else {
                                domain.release_connection_id(id);
                                owner.record_connection_id_released();
                                continue;
                            };
                            owner
                                .sockets
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(id, control);
                            owner.record_worker_spawned();
                            let connection_owner = owner.clone();
                            let driver = driver.clone();
                            let connection_domain = domain.clone();
                            let tls_config = tls_config();
                            let initial_deadline = match tls_config.as_ref() {
                                Some(_) if handshake_timeout < startup_total_deadline => (
                                    accepted + handshake_timeout,
                                    "PostgreSQL TLS handshake deadline exceeded",
                                ),
                                _ => (startup_deadline, "PostgreSQL startup deadline exceeded"),
                            };
                            let result = thread::Builder::new()
                                .name(format!("astersql-pg-{id}"))
                                .spawn(move || {
                                    let _worker_cleanup = WorkerCleanupGuard {
                                        owner: connection_owner.clone(),
                                        domain: connection_domain,
                                        id,
                                    };
                                    // Bind admission after `_worker_cleanup` so even early
                                    // returns or panics release unauthenticated accounting
                                    // before `WorkerCleanupGuard` marks the worker exited.
                                    let mut admission = admission;
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream.set_read_timeout(Some(PG_IO_TIMEOUT));
                                    let _ = stream.set_write_timeout(Some(PG_IO_TIMEOUT));
                                    #[cfg(test)]
                                    if let Some(sndbuf) = *connection_owner
                                        .socket_sndbuf_override
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    {
                                        set_tcp_socket_sndbuf_for_test(&stream, sndbuf);
                                    }
                                    let mut socket = PgTransport::Plain(
                                        PgDeadlineIo::with_deadline(stream, Some(initial_deadline)),
                                    );
                                    if !connection_owner.stopped.load(Ordering::Acquire) {
                                        let result = connection_owner.negotiate(
                                            &mut socket,
                                            id,
                                            driver.as_ref(),
                                            require_secure_transport,
                                            tls_config.as_ref(),
                                            startup_deadline,
                                            &mut admission,
                                        );
                                        if let Err(error) = result
                                            && socket.can_write_pg()
                                            && !connection_owner.stopped.load(Ordering::Acquire)
                                            && !matches!(
                                                error.kind(),
                                                io::ErrorKind::BrokenPipe
                                                    | io::ErrorKind::ConnectionReset
                                                    | io::ErrorKind::ConnectionAborted
                                                    | io::ErrorKind::NotConnected
                                                    | io::ErrorKind::WriteZero
                                                    | io::ErrorKind::TimedOut
                                                    | io::ErrorKind::WouldBlock
                                            )
                                        {
                                            let _ = write_connection_failure(&mut socket, &error);
                                        }
                                    }
                                    socket.close();
                                    admission.release();
                                });
                            match result {
                                Ok(worker) => {
                                    let tracked_len = {
                                        let mut workers = owner
                                            .workers
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        workers.push(worker);
                                        workers.len()
                                    };
                                    owner.record_tracked_workers_len(tracked_len);
                                }
                                Err(_) => {
                                    owner.record_worker_spawn_failed();
                                    owner
                                        .sockets
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .remove(&id);
                                    domain.release_connection_id(id);
                                    owner.record_connection_id_released();
                                }
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::ConnectionAborted
                                    | io::ErrorKind::ConnectionReset
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            })?;
        *service.accept.lock().unwrap() = Some(worker);
        Ok(service)
    }

    fn reap_finished_workers(&self) {
        #[cfg(test)]
        if self.pause_worker_reap.load(Ordering::Acquire) {
            return;
        }
        let running_workers = self
            .lifecycle_counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .running_workers;
        let socket_count = self
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let mut finished = Vec::new();
        {
            let mut workers = self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Each worker unregisters its socket and decrements running_workers
            // before exiting. Skip scanning only while every tracked handle is
            // still running and holds a registered socket.
            if workers.len() <= running_workers && workers.len() <= socket_count {
                return;
            }
            let mut index = 0;
            while index < workers.len() {
                if workers[index].is_finished() {
                    finished.push(workers.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            if workers.capacity() > 64 && workers.len().saturating_mul(4) <= workers.capacity() {
                let target_cap = workers.len().max(16);
                workers.shrink_to(target_cap);
            }
        }
        let reaped = finished.len();
        for worker in finished {
            let _ = worker.join();
        }
        if reaped > 0 {
            self.record_workers_joined(reaped, true);
        }
    }

    fn wake_all_connections(&self) {
        let pending: Vec<_> = self
            .pending_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for context in pending {
            context.cancel();
        }
        for active in self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            active.catalog_cancel.cancel();
            active.context.cancel();
        }
        for socket in self
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            socket.shutdown();
        }
        self.result_tracker.wake_pending_send_waiters();
    }

    pub fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        let _close_guard = self
            .close_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Wake blocked reads, auth exchanges, and active queries before joining
        // any thread so concurrent callers never wait behind unwoken workers.
        self.wake_all_connections();
        if let Some(worker) = self
            .accept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = worker.join();
        }
        // Wake again after the accept loop has exited so any connection accepted
        // in the final race window before `stopped` was observed is also woken.
        self.wake_all_connections();
        let workers = std::mem::take(
            &mut *self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let joined = workers.len();
        for worker in workers {
            let _ = worker.join();
        }
        if joined > 0 {
            self.record_workers_joined(joined, false);
        }
    }
    fn negotiate(
        &self,
        socket: &mut PgTransport,
        id: u64,
        driver: &dyn SessionDriver,
        secure: bool,
        tls_config: Option<&Arc<rustls::ServerConfig>>,
        startup_deadline: Instant,
        admission: &mut ConnectionAdmissionGuard,
    ) -> io::Result<()> {
        // Each plaintext probe is allowed once. A refused GSS probe may be
        // followed by SSL, but TLS ends encryption negotiation.
        let mut ssl = false;
        let mut gss = false;
        let startup = loop {
            let packet = read_initial(socket)?;
            self.admission_tracker.record_startup_packet(packet.len());
            let code = u32::from_be_bytes(packet[4..8].try_into().unwrap());
            match code {
                SSL_REQUEST | GSS_REQUEST => {
                    if socket.tls_state().is_some() {
                        return Err(invalid("encryption request inside TLS"));
                    }
                    let seen = if code == SSL_REQUEST {
                        &mut ssl
                    } else {
                        &mut gss
                    };
                    if *seen {
                        return Err(invalid("repeated encryption request"));
                    }
                    *seen = true;
                    match (code, tls_config) {
                        (SSL_REQUEST, Some(config)) => {
                            socket.upgrade_tls(config.clone(), startup_deadline)?
                        }
                        _ => socket.write_all(b"N")?,
                    }
                }
                CANCEL_REQUEST => {
                    socket.check_deadline()?;
                    if !(MIN_CANCEL_REQUEST_LEN..=MAX_CANCEL_REQUEST_LEN).contains(&packet.len()) {
                        return Err(invalid("invalid cancel key length"));
                    }
                    let pid = u32::from_be_bytes(packet[8..12].try_into().unwrap());
                    self.cancel(pid, &packet[12..]);
                    return Ok(());
                }
                _ => {
                    socket.check_deadline()?;
                    match parse_startup_message(&packet) {
                        Ok(startup) => break startup,
                        Err(error @ StartupError::UnsupportedVersion(_)) => {
                            write_error(socket, "FATAL", "0A000", &error.to_string())?;
                            return Ok(());
                        }
                        Err(error) => {
                            write_error(socket, "FATAL", "08P01", &error.to_string())?;
                            return Ok(());
                        }
                    }
                }
            }
        };
        let tls_state = socket.tls_state();
        if secure && tls_state.is_none() {
            write_error(
                socket,
                "FATAL",
                "08004",
                "PostgreSQL secure transport is required",
            )?;
            return Ok(());
        }
        let pq_options: Vec<&str> = startup
            .parameters
            .keys()
            .filter(|name| name.starts_with("_pq_."))
            .map(String::as_str)
            .collect();
        let negotiated_version = startup.protocol_version.min(PROTOCOL_VERSION);
        if startup.protocol_version > PROTOCOL_VERSION || !pq_options.is_empty() {
            let mut body = PROTOCOL_VERSION.to_be_bytes().to_vec();
            body.extend_from_slice(&(pq_options.len() as u32).to_be_bytes());
            for option in &pq_options {
                body.extend_from_slice(option.as_bytes());
                body.push(0);
            }
            write_message(socket, b'v', &body)?;
        }
        let Some(user) = startup.parameters.get("user").filter(|s| !s.is_empty()) else {
            return Err(invalid("startup user is required"));
        };
        let mut application_name = String::new();
        let mut date_order = astersql_types::pg_temporal::PgDateOrder::default();
        let mut extra_float_digits = 1i32;
        let mut time_zone = "UTC".to_owned();
        let mut interval_style = None;
        for (name, value) in &startup.parameters {
            if name.starts_with("_pq_.")
                || matches!(name.as_str(), "user" | "database" | "search_path" | "options")
            {
                continue;
            }
            if name.eq_ignore_ascii_case("application_name") {
                application_name = crate::pg_session::normalize_application_name(value);
            } else if name.eq_ignore_ascii_case("replication") {
                match value.to_ascii_lowercase().as_str() {
                    "true" | "on" | "yes" | "1" | "database" => {
                        write_error(
                            socket,
                            "FATAL",
                            "0A000",
                            "PostgreSQL replication connections are not supported",
                        )?;
                        return Ok(());
                    }
                    "false" | "off" | "no" | "0" => {}
                    _ => {
                        write_error(
                            socket,
                            "FATAL",
                            "22023",
                            "invalid value for parameter \"replication\"",
                        )?;
                        return Ok(());
                    }
                }
            } else if name.eq_ignore_ascii_case("client_encoding") {
                if let Err((state, message)) = crate::pg_session::validate_client_encoding(value) {
                    write_error(socket, "FATAL", state, &message)?;
                    return Ok(());
                }
            } else if name.eq_ignore_ascii_case("datestyle") {
                match crate::pg_session::parse_datestyle_value(value) {
                    Ok(Some(order)) => date_order = order,
                    Ok(None) => {}
                    Err((state, message)) => {
                        write_error(socket, "FATAL", state, &message)?;
                        return Ok(());
                    }
                }
            } else if name.eq_ignore_ascii_case("intervalstyle") {
                let Some(style) = astersql_types::pg_temporal::PgIntervalStyle::parse(value) else {
                    write_error(socket, "FATAL", "0A000", "unsupported IntervalStyle")?;
                    return Ok(());
                };
                interval_style = Some(style);
            } else if name.eq_ignore_ascii_case("extra_float_digits") {
                match crate::pg_session::validate_extra_float_digits(value) {
                    Ok(digits) => extra_float_digits = digits,
                    Err((state, message)) => {
                        write_error(socket, "FATAL", state, &message)?;
                        return Ok(());
                    }
                }
            } else if name.eq_ignore_ascii_case("timezone") {
                if let Err((state, message)) = crate::pg_session::validate_time_zone_chars(value) {
                    write_error(socket, "FATAL", state, &message)?;
                    return Ok(());
                }
                time_zone = value.clone();
            } else {
                write_error(socket, "FATAL", "0A000", "unsupported startup parameter")?;
                return Ok(());
            }
        }
        let mut pg_session = match crate::pg_session::PgSession::from_startup_options(
            startup.parameters.get("search_path").map(String::as_str),
            startup.parameters.get("options").map(String::as_str),
        ) {
            Ok(session) => session,
            Err((state, _)) => {
                write_error(socket, "FATAL", state, "invalid PostgreSQL startup options")?;
                return Ok(());
            }
        };
        let pid = astersql_expression::pg_backend_pid(id)
            .ok_or_else(|| invalid("missing PostgreSQL connection identity"))?
            as u32;
        let peer_host = socket.peer_addr()?.ip().to_string();
        // Use one deadline across both SCRAM rounds and the startup handoff.
        socket.begin_authentication(Instant::now() + self.auth_total_deadline())?;
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        // Open without a database, then select it only after authentication.
        let context = match driver.open_ctx_with_dialect(
            id,
            0,
            45,
            "",
            tls_state.as_ref(),
            astersql_parser_ast::SqlDialect::PostgreSQL,
        ) {
            Ok(c) => c,
            Err(_) => {
                if !self.stopped.load(Ordering::Acquire) {
                    write_error(
                        socket,
                        "FATAL",
                        "08006",
                        "could not open PostgreSQL session",
                    )?;
                }
                return Ok(());
            }
        };
        self.record_context_opened();
        context.set_pg_result_tracker(Some(Arc::clone(&self.result_tracker)));
        self.pending_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, context.clone());
        let result = (|| {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(false);
            }
            socket.check_deadline()?;
            let scram_final = if context.pg_uses_legacy_startup_auth(user) {
                // The driver explicitly selects the existing bootstrap/native path
                // before any SASL exchange starts.
                let Ok(plugin) = context.auth_plugin_for_user(user, &peer_host) else {
                    write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
                    return Ok(false);
                };
                if plugin != AUTH_NATIVE_PASSWORD {
                    write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
                    return Ok(false);
                }
                let request = AuthRequest {
                    identity: AuthIdentity {
                        username: user.clone(),
                        hostname: peer_host,
                        plugin,
                    },
                    auth_data: Vec::new(),
                    salt: Vec::new(),
                    tls_state,
                    attributes: BTreeMap::new(),
                };
                if context.authenticate(&request).is_err() {
                    write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
                    return Ok(false);
                }
                None
            } else {
                let Some((signature, identity)) = scram_exchange_with_budget(
                    socket,
                    context.as_ref(),
                    user,
                    &peer_host,
                    PG_FROZEN_AUTH_BUDGET_SPEC,
                    Some(&self.auth_tracker),
                )?
                else {
                    return Ok(false);
                };
                socket.check_deadline()?;
                if context.pg_finish_scram(identity).is_err() {
                    write_error(
                        socket,
                        "FATAL",
                        "08006",
                        "could not establish PostgreSQL session identity",
                    )?;
                    return Ok(false);
                }
                Some(signature)
            };
            socket.check_deadline()?;
            let requested_db = startup
                .parameters
                .get("database")
                .filter(|s| !s.is_empty())
                .map(String::as_str);
            let target_db = requested_db.unwrap_or(user.as_str());
            if let Err(e) = context.use_db(target_db, &CancellationToken::new()) {
                let state = if matches!(&e, crate::conn::ConnError::PgFunction(_)) {
                    sqlstate(&e)
                } else {
                    "3D000"
                };
                if requested_db.is_none()
                    && state == "3D000"
                    && context.pg_uses_legacy_startup_auth(user)
                {
                    let _ = context.use_db("test", &CancellationToken::new());
                } else {
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(false);
                    }
                    let message = match state {
                        "42501" => "permission denied for database",
                        "55000" => "database is not currently accepting connections",
                        "0A000" => {
                            "database connection policy requires explicit administrator migration"
                        }
                        _ => "could not select PostgreSQL startup database",
                    };
                    write_error(socket, "FATAL", state, message)?;
                    return Ok(false);
                }
            }
            if self.stopped.load(Ordering::Acquire) {
                return Ok(false);
            }
            socket.check_deadline()?;
            // Startup values above are restricted to timezone name characters,
            // so this literal cannot introduce SQL or alter session sql_mode.
            if context
                .execute_query(
                    &format!("SET time_zone = '{time_zone}'"),
                    false,
                    &CancellationToken::new(),
                )
                .is_err()
            {
                if self.stopped.load(Ordering::Acquire) {
                    return Ok(false);
                }
                write_error(socket, "FATAL", "22023", "could not set startup time zone")?;
                return Ok(false);
            }
            if let Some(style) = interval_style {
                context
                    .pg_interval_style(Some(
                        astersql_types::pg_temporal::PgIntervalSetting::Startup(style),
                    ))
                    .map_err(|_| invalid("could not set startup interval style"))?;
            }
            if context.pg_date_context(Some(date_order)).is_err() {
                if self.stopped.load(Ordering::Acquire) {
                    return Ok(false);
                }
                write_error(socket, "FATAL", "22023", "could not set startup date style")?;
                return Ok(false);
            }
            pg_session.set_startup_settings(
                application_name,
                time_zone,
                date_order,
                extra_float_digits,
            );
            // Apply the authenticated connection's initial path before ReadyForQuery.
            if pg_session
                .effective_explicit_path(context.as_ref())
                .is_err()
            {
                if self.stopped.load(Ordering::Acquire) {
                    return Ok(false);
                }
                write_error(
                    socket,
                    "FATAL",
                    "08006",
                    "could not resolve startup search path",
                )?;
                return Ok(false);
            }
            let key_length = self.resolve_cancel_key_length(negotiated_version);
            if !is_valid_cancel_secret_len(negotiated_version, key_length) {
                return Err(invalid("invalid cancel key length"));
            }
            let mut key = vec![0; key_length];
            self.fill_cancel_secret(&mut key)?;
            #[cfg(test)]
            maybe_pause_auth_complete_barrier(id, pid, &self.stopped);
            #[cfg(test)]
            if let Some(barrier) = self
                .auth_promotion_barrier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                barrier.wait();
            }
            let promotion_rejection: Option<&'static str> = {
                let mut registry = self
                    .active
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.stopped.load(Ordering::Acquire) {
                    key.fill(0);
                    return Ok(false);
                }
                socket.check_deadline()?;
                match registry.entry(pid) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        if admission.try_promote_to_authenticated() {
                            entry.insert(Active {
                                connection_id: id,
                                protocol_version: negotiated_version,
                                key: key.clone(),
                                context: context.clone(),
                                executing: false,
                                generation: 0,
                                catalog_cancel: Arc::new(CancellationToken::new()),
                            });
                            None
                        } else {
                            Some("too many authenticated connections")
                        }
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {
                        Some("PostgreSQL backend identity is in use")
                    }
                }
            };
            if let Some(message) = promotion_rejection {
                key.fill(0);
                write_error(socket, "FATAL", "53300", message)?;
                return Ok(false);
            }
            self.pending_contexts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            if self.stopped.load(Ordering::Acquire) {
                key.fill(0);
                return Ok(false);
            }
            if let Some(message) = scram_final {
                #[cfg(test)]
                let message = match self.scram_signature_probe.lock().unwrap().as_mut() {
                    Some(probe) => probe.final_message(message),
                    None => message,
                };
                write_authentication(socket, 12, message.as_bytes())?;
            }
            write_authentication(socket, 0, b"")?;
            // PG protocol compatibility baseline; retain the product identity.
            let date_style = pg_session.date_style_display();
            for (name, value) in [
                ("application_name", pg_session.application_name()),
                ("client_encoding", "UTF8"),
                ("server_encoding", "UTF8"),
                ("standard_conforming_strings", "on"),
                ("DateStyle", date_style.as_str()),
                ("TimeZone", pg_session.time_zone()),
                ("server_version", astersql_expression::pg_server_version()),
            ] {
                let mut body = name.as_bytes().to_vec();
                body.push(0);
                body.extend_from_slice(value.as_bytes());
                body.push(0);
                write_message(socket, b'S', &body)?;
            }
            let mut body = pid.to_be_bytes().to_vec();
            body.extend_from_slice(&key);
            let write_key_result = write_message(socket, b'K', &body);
            body.fill(0);
            key.fill(0);
            write_key_result?;
            write_message(
                socket,
                b'Z',
                if context.in_transaction() { b"T" } else { b"I" },
            )?;
            socket.finish_authentication()?;
            socket.set_read_timeout(Some(context.wait_timeout()))?;
            let mut extended = crate::pg_extended::Extended::new(self.startup_epoch_micros)
                .with_copy_in_tracker(self.copy_in_tracker.clone())
                .with_copy_out_tracker(self.copy_out_tracker.clone())
                .with_object_tracker(self.object_tracker.clone())
                .with_result_tracker(self.result_tracker.clone())
                .with_admission_tracker(self.admission_tracker.clone());
            extended.session = pg_session;
            let mut discard_copy_in_tail = false;
            let mut inflight = ConnInflightGuard::new(self.admission_tracker.clone());
            loop {
                if self.stopped.load(Ordering::Acquire) {
                    return Ok(true);
                }
                let (tag, body) = match read_message(socket, FrontendPhase::Ready) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(true),
                    Err(e) => return Err(e),
                };
                #[cfg(test)]
                if let Some(probe) = self.scram_signature_probe.lock().unwrap().as_mut() {
                    probe.frontend_message(tag);
                }
                if tag == b'X' {
                    if body.is_empty() {
                        return Ok(true);
                    }
                    return Err(invalid("Terminate must be empty"));
                }
                let frame_wire_bytes = body.len().saturating_add(5);
                self.admission_tracker
                    .record_frontend_frame(frame_wire_bytes);
                if discard_copy_in_tail {
                    match tag {
                        b'd' | b'H' => continue,
                        b'c' | b'f' => {
                            discard_copy_in_tail = false;
                            continue;
                        }
                        _ => {
                            discard_copy_in_tail = false;
                        }
                    }
                }
                let is_valid_sync = tag == b'S' && body.is_empty();
                if extended.is_failed() {
                    if is_valid_sync {
                        inflight.add_message(frame_wire_bytes);
                        let outcome = extended.handle(
                            tag,
                            &body,
                            socket,
                            &context,
                            None,
                            Some(&self.stopped),
                            |_, _, _| unreachable!("Sync does not execute prepared statement"),
                        )?;
                        match outcome {
                            crate::pg_extended::HandleOutcome::Handled => {
                                inflight.clear();
                                continue;
                            }
                            crate::pg_extended::HandleOutcome::Terminate => return Ok(true),
                            crate::pg_extended::HandleOutcome::SimpleQuery => {
                                unreachable!("Sync does not yield SimpleQuery")
                            }
                        }
                    }
                    if tag == b'S' {
                        let outcome = extended.handle(
                            tag,
                            &body,
                            socket,
                            &context,
                            None,
                            Some(&self.stopped),
                            |_, _, _| {
                                unreachable!("malformed Sync does not execute prepared statement")
                            },
                        )?;
                        if matches!(outcome, crate::pg_extended::HandleOutcome::Terminate) {
                            return Ok(true);
                        }
                    }
                    continue;
                }
                if tag == b'Q' {
                    if inflight.commands > 0
                        && let Err(rejection) =
                            inflight.check_pipeline_budget(frame_wire_bytes, false)
                    {
                        self.admission_tracker
                            .record_pipeline_budget_rejection(rejection);
                        extended.abort_implicit_transaction_for_error(&context);
                        for (ps_tag, ps_body) in extended.session.take_parameter_statuses() {
                            write_message(socket, ps_tag, &ps_body)?;
                        }
                        write_error(socket, "ERROR", "54000", rejection.message())?;
                        inflight.clear();
                        write_message(
                            socket,
                            b'Z',
                            &[extended.session.transaction_status(context.as_ref())],
                        )?;
                        continue;
                    }
                } else if !is_valid_sync
                    && let Err(rejection) = inflight.check_pipeline_budget(frame_wire_bytes, true)
                {
                    self.admission_tracker
                        .record_pipeline_budget_rejection(rejection);
                    extended.enter_failed_state(&context);
                    write_error(socket, "ERROR", "54000", rejection.message())?;
                    continue;
                }
                inflight.add_message(frame_wire_bytes);
                // Every Execute, including a resumed portal, participates in
                // the existing active-command cancellation generation. Queued
                // Execute messages discarded while recovering to Sync must not
                // enter with_query or advance the backend's execution generation.
                // A valid empty Sync that owns a pending implicit COMMIT also
                // participates in active-command cancellation so CancelRequest
                // arriving before the commit can abort and roll back cleanly.
                let execute_active = (tag == b'E' && !extended.is_failed())
                    || (tag == b'S'
                        && body.is_empty()
                        && extended.has_pending_implicit_commit());
                let alive_probe_enabled = tag == b'E'
                    && !extended.is_failed()
                    && extended.portal_allows_alive_probe(&body);
                let _alive_probe =
                    PgAliveProbeGuard::install(context.as_ref(), socket, alive_probe_enabled);
                let mut handle = |cancel: Option<Arc<CancellationToken>>| {
                    extended.handle(
                        tag,
                        &body,
                        socket,
                        &context,
                        cancel.as_deref(),
                        Some(&self.stopped),
                        |statement, args, catalog| {
                            if let Some(catalog) = catalog {
                                let cancel = self.catalog_cancel(pid);
                                let result = catalog.execute(context.as_ref(), &cancel);
                                if result.is_ok() && cancel.is_cancelled() {
                                    return Ok(Err(crate::conn::ConnError::Session(
                                        "Query execution was interrupted".to_owned(),
                                    )));
                                }
                                return Ok(result);
                            }
                            let cancel = self.catalog_cancel(pid);
                            let result =
                                context.execute_prepared_streaming(statement, args, &cancel);
                            // The shared executor can reset its SQLKiller while
                            // initializing statement memory arbitration. Preserve
                            // this Execute's cancellation until its result boundary,
                            // before publishing success or committing at Sync.
                            if let Ok(item) = &result
                                && cancel.is_cancelled()
                            {
                                if let Some(source) = &item.result_set {
                                    let _ = source.close();
                                }
                                if let Some(lifecycle) = &item.response_lifecycle {
                                    lifecycle.finish();
                                }
                                return Ok(Err(crate::conn::ConnError::Session(
                                    "Query execution was interrupted".to_owned(),
                                )));
                            }
                            Ok(result)
                        },
                    )
                };
                let outcome = if execute_active {
                    match self.try_with_query(pid, |_| handle(Some(self.catalog_cancel(pid)))) {
                        Ok(inner) => inner?,
                        Err(QueryExecutionError::Io(err)) => return Err(err),
                        Err(QueryExecutionError::ActiveLimitExceeded) => {
                            if tag == b'S' {
                                extended.abort_implicit_transaction_for_error(&context);
                                for (ps_tag, ps_body) in extended.session.take_parameter_statuses()
                                {
                                    write_message(socket, ps_tag, &ps_body)?;
                                }
                                write_error(
                                    socket,
                                    "ERROR",
                                    "53300",
                                    "too many active executing queries",
                                )?;
                                inflight.clear();
                                write_message(
                                    socket,
                                    b'Z',
                                    &[extended.session.transaction_status(context.as_ref())],
                                )?;
                            } else {
                                extended.enter_failed_state(&context);
                                write_error(
                                    socket,
                                    "ERROR",
                                    "53300",
                                    "too many active executing queries",
                                )?;
                            }
                            crate::pg_extended::HandleOutcome::Handled
                        }
                    }
                } else {
                    handle(None)?
                };
                drop(_alive_probe);
                match outcome {
                    crate::pg_extended::HandleOutcome::Handled => {
                        if tag == b'S' && body.is_empty() {
                            inflight.clear();
                        }
                        continue;
                    }
                    crate::pg_extended::HandleOutcome::SimpleQuery => {}
                    crate::pg_extended::HandleOutcome::Terminate => return Ok(true),
                }
                if tag == b'Q' {
                    struct ClearInflightOnExit<'a>(&'a mut ConnInflightGuard);
                    impl Drop for ClearInflightOnExit<'_> {
                        fn drop(&mut self) {
                            self.0.clear();
                        }
                    }
                    let _clear_simple_inflight = ClearInflightOnExit(&mut inflight);
                    extended.session.relation_error_position = None;
                    extended.session.function_error_hint = None;
                    extended.session.error_detail = None;
                    extended.reset_unnamed(&context);
                    let sql = body
                        .strip_suffix(&[0])
                        .filter(|sql| !sql.contains(&0))
                        .and_then(|sql| std::str::from_utf8(sql).ok());
                    if let Some(sql) = sql {
                        if sql.len() > self.input_budget().max_sql_text_bytes {
                            self.admission_tracker.record_sql_text_budget_rejection();
                            extended.session.record_error(context.as_ref());
                            write_error(
                                socket,
                                "ERROR",
                                "54000",
                                "SQL text exceeds maximum byte budget",
                            )?;
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        self.admission_tracker.record_sql_text_bytes(sql.len());
                        if self.query_block(socket, pid, sql, &context, &mut extended.session)? {
                            extended.clear_portals_if_idle(&context);
                            continue;
                        }
                        match self.copy_query_block(
                            socket,
                            pid,
                            sql,
                            &context,
                            &mut extended.session,
                            &mut discard_copy_in_tail,
                        )? {
                            CopyBlockOutcome::NotApplicable => {}
                            CopyBlockOutcome::Handled => {
                                extended.clear_portals_if_idle(&context);
                                continue;
                            }
                            CopyBlockOutcome::Terminate => return Ok(true),
                        }
                        if let Some(result) = extended.deallocate_query(sql, &context) {
                            match result {
                                Ok(()) => write_message(socket, b'C', b"DEALLOCATE\0")?,
                                Err((state, message)) => {
                                    extended.session.record_error(context.as_ref());
                                    write_error(socket, "ERROR", state, &message)?;
                                }
                            }
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        let session_query = crate::pg_session::SessionQuery::parse(sql);
                        if let Ok(Some(query)) = &session_query {
                            if let Err((state, message)) =
                                extended.session.check_session_transaction_command(
                                    Some(query.command()),
                                    Some(query),
                                    context.as_ref(),
                                )
                            {
                                extended.session.record_error(context.as_ref());
                                write_error(socket, "ERROR", state, &message)?;
                                write_message(
                                    socket,
                                    b'Z',
                                    &[extended.session.transaction_status(context.as_ref())],
                                )?;
                                continue;
                            }
                            let session_execution = match self.try_with_query(pid, |context| {
                                extended.session.execute(query, context.as_ref())
                            }) {
                                Ok(res) => res,
                                Err(QueryExecutionError::Io(err)) => return Err(err),
                                Err(QueryExecutionError::ActiveLimitExceeded) => {
                                    extended.session.record_error(context.as_ref());
                                    write_error(
                                        socket,
                                        "ERROR",
                                        "53300",
                                        "too many active executing queries",
                                    )?;
                                    write_message(
                                        socket,
                                        b'Z',
                                        &[extended.session.transaction_status(context.as_ref())],
                                    )?;
                                    continue;
                                }
                            };
                            for (tag, body) in query.notices(context.as_ref()) {
                                write_message(socket, tag, &body)?;
                            }
                            match session_execution {
                                Ok(result) => {
                                    for (tag, body) in extended.session.take_database_notices() {
                                        write_message(socket, tag, &body)?;
                                    }
                                    for (tag, body) in extended.session.take_parameter_statuses() {
                                        write_message(socket, tag, &body)?;
                                    }
                                    let send_deadline =
                                        Instant::now() + self.total_send_deadline();
                                    let session_write =
                                        crate::pg_transport::PgResponseSendScope::enter(
                                            socket,
                                            send_deadline,
                                        )
                                        .and_then(|mut scope| {
                                            crate::pg_result::write_result_with_budget(
                                                scope.transport(),
                                                &result,
                                                query.command(),
                                                crate::pg_result::interval_style(
                                                    &result,
                                                    context.as_ref(),
                                                )
                                                .map_err(io::Error::other)?,
                                                self.result_tracker.output_bounds_budget(),
                                                Some(self.result_tracker.as_ref()),
                                            )
                                        });
                                    if let Err(error) = session_write {
                                        if error.kind() == io::ErrorKind::InvalidData {
                                            extended.session.record_error(context.as_ref());
                                            write_error(
                                                socket,
                                                "ERROR",
                                                crate::pg_result::encoding_sqlstate(&error),
                                                &error.to_string(),
                                            )?;
                                        } else {
                                            if crate::pg_transport::is_total_send_deadline_error(
                                                &error,
                                            ) {
                                                self.result_tracker.record_send_deadline_abort();
                                            } else {
                                                self.result_tracker.record_output_write_failure();
                                            }
                                            socket.mark_framing_broken();
                                            return Err(error);
                                        }
                                    }
                                }
                                Err(error) => {
                                    // These sequence failures arise during execution,
                                    // after the simple-query result descriptor.
                                    if matches!(
                                        query,
                                        crate::pg_session::SessionQuery::Sequence(_, Some(_))
                                    ) && matches!(
                                        sqlstate(&error),
                                        "55000" | "2200H" | "22003" | "42501" | "42809"
                                    ) {
                                        let m = query.metadata();
                                        let result = crate::conn::QueryResult {
                                            columns: m.columns,
                                            native_types: m.native_types,
                                            column_origins: m.column_origins,
                                            catalog_column_origins: m.catalog_column_origins,
                                            ..Default::default()
                                        };
                                        let messages = crate::pg_result::encode_formats(
                                            &result,
                                            query.command(),
                                            &[],
                                        )
                                        .map_err(io::Error::other)?;
                                        write_message(socket, messages[0].0, &messages[0].1)?;
                                    }
                                    extended.session.record_error(context.as_ref());
                                    if let Some(hint) = temporal_error_hint(&error) {
                                        write_function_error(
                                            socket,
                                            sqlstate(&error),
                                            &error.to_string(),
                                            None,
                                            Some(hint),
                                        )?;
                                    } else if let Some(detail) = temporal_error_detail(&error) {
                                        write_error_detail(
                                            socket,
                                            sqlstate(&error),
                                            &error.to_string(),
                                            detail,
                                        )?;
                                    } else if let crate::conn::ConnError::PgFunction(function) =
                                        &error
                                    {
                                        let position = function.position.and_then(|offset| {
                                            sql.get(..offset)
                                                .map(|prefix| prefix.chars().count() + 1)
                                        });
                                        write_function_error_with_severity(
                                            socket,
                                            "ERROR",
                                            function.state,
                                            &function.message,
                                            position,
                                            function.hint,
                                            function.detail,
                                        )?;
                                    } else if let crate::conn::ConnError::PgArray(array) = &error {
                                        let position = array.position.and_then(|offset| {
                                            sql.get(..offset)
                                                .map(|prefix| prefix.chars().count() + 1)
                                        });
                                        write_sql_error(
                                            socket,
                                            array.state,
                                            &error.to_string(),
                                            sql,
                                            position,
                                        )?;
                                    } else {
                                        write_error(
                                            socket,
                                            "ERROR",
                                            sqlstate(&error),
                                            &error.to_string(),
                                        )?
                                    }
                                }
                            }
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        if let Err((state, message)) = session_query {
                            extended.session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            write_message(
                                socket,
                                b'Z',
                                &[extended.session.transaction_status(context.as_ref())],
                            )?;
                            continue;
                        }
                        match crate::pg_sql::parse_copy_directive(sql) {
                            Ok(Some(directive)) => {
                                let validated = match &directive {
                                    crate::pg_copy::CopyDirective::StartReplication { .. } => {
                                        crate::pg_copy::validate_simple_copy_open(&directive)
                                    }
                                    crate::pg_copy::CopyDirective::Copy(_) => extended
                                        .session
                                        .check_transaction_command(Some("COPY"), context.as_ref())
                                        .map_err(|(state, message)| {
                                            crate::pg_copy::CopyError::new(state, message, None)
                                        })
                                        .and_then(|()| {
                                            crate::pg_copy::validate_simple_copy_open(&directive)
                                        }),
                                };
                                match validated {
                                    Ok(stmt) => {
                                        let outcome = match self.try_with_query(pid, |context| {
                                            let cancel = self.catalog_cancel(pid);
                                            match stmt.direction {
                                                crate::pg_copy::CopyDirection::From => {
                                                    crate::pg_copy::execute_copy_in(
                                                        socket,
                                                        sql,
                                                        stmt,
                                                        context.as_ref(),
                                                        &mut extended.session,
                                                        &cancel,
                                                        Some(&self.stopped),
                                                        &self.copy_in_tracker,
                                                    )
                                                }
                                                crate::pg_copy::CopyDirection::To => {
                                                    let _alive_probe = PgAliveProbeGuard::install(
                                                        context.as_ref(),
                                                        socket,
                                                        true,
                                                    );
                                                    crate::pg_copy::execute_copy_out(
                                                        socket,
                                                        sql,
                                                        stmt,
                                                        context.as_ref(),
                                                        &mut extended.session,
                                                        &cancel,
                                                        Some(&self.stopped),
                                                        self.startup_epoch_micros,
                                                        &self.copy_out_tracker,
                                                    )
                                                }
                                            }
                                        }) {
                                            Ok(res) => res?,
                                            Err(QueryExecutionError::Io(err)) => return Err(err),
                                            Err(QueryExecutionError::ActiveLimitExceeded) => {
                                                extended.session.record_error(context.as_ref());
                                                write_error(
                                                    socket,
                                                    "ERROR",
                                                    "53300",
                                                    "too many active executing queries",
                                                )?;
                                                write_message(
                                                    socket,
                                                    b'Z',
                                                    &[extended
                                                        .session
                                                        .transaction_status(context.as_ref())],
                                                )?;
                                                continue;
                                            }
                                        };
                                        match outcome {
                                            crate::pg_copy::CopyExecutionOutcome::Completed {
                                                ..
                                            } => {
                                                extended
                                                    .session
                                                    .record_success(Some("COPY"), context.as_ref());
                                                extended.clear_portals_if_idle(&context);
                                                context.finish_protocol_response(Duration::ZERO);
                                            }
                                            crate::pg_copy::CopyExecutionOutcome::Failed {
                                                discard_tail,
                                            } => {
                                                extended.session.record_error(context.as_ref());
                                                extended.clear_portals_if_idle(&context);
                                                discard_copy_in_tail = discard_tail;
                                                context.finish_protocol_response(Duration::ZERO);
                                            }
                                            crate::pg_copy::CopyExecutionOutcome::Terminate => {
                                                return Ok(true);
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        extended.session.record_error(context.as_ref());
                                        let position = error.pg_position(sql);
                                        write_error_position(
                                            socket,
                                            "ERROR",
                                            error.state,
                                            &error.message,
                                            position,
                                        )?;
                                    }
                                }
                                write_message(
                                    socket,
                                    b'Z',
                                    &[extended.session.transaction_status(context.as_ref())],
                                )?;
                                continue;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                extended.session.record_error(context.as_ref());
                                let position = error.pg_position(sql);
                                write_error_position(
                                    socket,
                                    "ERROR",
                                    error.state,
                                    &error.message,
                                    position,
                                )?;
                                write_message(
                                    socket,
                                    b'Z',
                                    &[extended.session.transaction_status(context.as_ref())],
                                )?;
                                continue;
                            }
                        }
                        let catalog = crate::pg_catalog::CatalogQuery::parse_session(
                            sql,
                            context.as_ref(),
                            &extended.session,
                        );
                        let temporal_diagnostics =
                            crate::pg_result::time_precision_diagnostics(sql);
                        let parsed = if let Err(error) = &temporal_diagnostics {
                            Err(error.clone())
                        } else if let Err(error) = &catalog {
                            Err(error.clone())
                        } else if catalog.as_ref().is_ok_and(|query| query.is_some()) {
                            Ok((std::borrow::Cow::Borrowed(sql), Some("SELECT")))
                        } else {
                            crate::pg_name::adapt(sql, context.as_ref(), &mut extended.session)
                                .and_then(|sql| {
                                    crate::pg_sql::adapt_with_session(
                                        &sql,
                                        context.as_ref(),
                                        &extended.session,
                                    )
                                })
                                .and_then(|sql| {
                                    crate::pg_result::adapt_session_query(
                                        &sql,
                                        self.startup_epoch_micros,
                                    )
                                    .map(|s| s.into_owned())
                                })
                                .and_then(|sql| {
                                    crate::pg_result::command(&sql)
                                        .map(|command| (std::borrow::Cow::Owned(sql), command))
                                })
                        };
                        let original_sql = sql;
                        match parsed {
                            Ok((_, None)) => write_message(socket, b'I', &[])?,
                            Ok((sql, Some(command))) => {
                                for (tag, body) in temporal_diagnostics.as_ref().unwrap() {
                                    write_message(socket, *tag, body)?;
                                }
                                if let Err((state, message)) = extended
                                    .session
                                    .check_transaction_command(Some(command), context.as_ref())
                                {
                                    extended.session.record_error(context.as_ref());
                                    write_error(socket, "ERROR", state, &message)?;
                                    write_message(
                                        socket,
                                        b'Z',
                                        &[extended.session.transaction_status(context.as_ref())],
                                    )?;
                                    continue;
                                }
                                let failed_commit =
                                    extended.session.failed_commit(command, context.as_ref());
                                let (sql, command) = if failed_commit {
                                    (std::borrow::Cow::Borrowed("ROLLBACK"), "ROLLBACK")
                                } else {
                                    (sql, command)
                                };
                                if let Some(messages) = extended
                                    .session
                                    .repeated_begin(command, context.as_ref())
                                    .or_else(|| {
                                        extended.session.outside_end(command, context.as_ref())
                                    })
                                {
                                    for (tag, body) in messages {
                                        write_message(socket, tag, &body)?;
                                    }
                                    write_message(
                                        socket,
                                        b'Z',
                                        &[extended.session.transaction_status(context.as_ref())],
                                    )?;
                                    continue;
                                }
                                if command == "INSERT" {
                                    if let Err((state, message)) = crate::pg_extended::conflict_plan(
                                        &sql,
                                        context.as_ref(),
                                        true,
                                    ) {
                                        extended.session.record_error(context.as_ref());
                                        write_error(socket, "ERROR", state, &message)?;
                                        write_message(
                                            socket,
                                            b'Z',
                                            &[extended
                                                .session
                                                .transaction_status(context.as_ref())],
                                        )?;
                                        continue;
                                    }
                                }
                                let utility_notices = if command == "DROP TABLE" {
                                    crate::pg_name::drop_if_exists_notices(
                                        original_sql,
                                        context.as_ref(),
                                    )
                                } else {
                                    vec![]
                                };
                                let install_alive_probe = matches!(
                                    command,
                                    "SELECT" | "INSERT" | "UPDATE" | "DELETE"
                                );
                                let should_terminate = match self.try_with_query(
                                    pid,
                                    |context| -> io::Result<bool> {
                                        let cancel = self.catalog_cancel(pid);
                                        let mut committed_before_cancel = false;
                                        let query_started = Instant::now();
                                        let _active_query = self.result_tracker.begin_query();
                                        let _alive_probe = PgAliveProbeGuard::install(
                                            context.as_ref(),
                                            socket,
                                            install_alive_probe,
                                        );
                                        let execution = if let Some(catalog) =
                                            catalog.as_ref().ok().and_then(|query| query.as_ref())
                                        {
                                            let result = catalog
                                                .execute(context.as_ref(), &cancel)
                                                .map(|result| vec![result]);
                                            if result.is_ok() && cancel.is_cancelled() {
                                                Err(crate::conn::ConnError::Session(
                                                    "Query execution was interrupted".to_owned(),
                                                ))
                                            } else {
                                                result
                                            }
                                        } else {
                                            let result =
                                                context.execute_query(&sql, false, &cancel);
                                            // The shared executor can reset its SQLKiller while
                                            // initializing statement memory arbitration. Preserve
                                            // this Query's cancellation until its result boundary
                                            // so no RowDescription/DataRow/CommandComplete is emitted
                                            // after CancelRequest hits the active command.
                                            if let Ok(results) = &result
                                                && cancel.is_cancelled()
                                            {
                                                for item in results {
                                                    if let Some(lifecycle) =
                                                        &item.response_lifecycle
                                                    {
                                                        lifecycle.finish();
                                                    }
                                                }
                                                if command == "COMMIT" && !context.in_transaction()
                                                {
                                                    committed_before_cancel = true;
                                                }
                                                Err(crate::conn::ConnError::Session(
                                                    "Query execution was interrupted".to_owned(),
                                                ))
                                            } else {
                                                result
                                            }
                                        };
                                        let exec_duration = query_started.elapsed();
                                        drop(_alive_probe);
                                        match execution {
                                            Ok(results) => {
                                                if self.stopped.load(Ordering::Acquire)
                                                    || !socket.is_peer_alive()
                                                {
                                                    for result in &results {
                                                        if let Some(lifecycle) =
                                                            &result.response_lifecycle
                                                        {
                                                            lifecycle.finish();
                                                        }
                                                    }
                                                    drop(_active_query);
                                                    context
                                                        .finish_protocol_response(Duration::ZERO);
                                                    socket.mark_framing_broken();
                                                    return Ok(true);
                                                }
                                                if cancel.is_cancelled() {
                                                    for result in &results {
                                                        if let Some(lifecycle) =
                                                            &result.response_lifecycle
                                                        {
                                                            lifecycle.finish();
                                                        }
                                                    }
                                                    drop(_active_query);
                                                    if command == "COMMIT"
                                                        && !context.in_transaction()
                                                    {
                                                        extended.session.record_success(
                                                            Some(command),
                                                            context.as_ref(),
                                                        );
                                                        for (tag, body) in extended
                                                            .session
                                                            .take_parameter_statuses()
                                                        {
                                                            write_message(socket, tag, &body)?;
                                                        }
                                                    } else {
                                                        extended
                                                            .session
                                                            .record_error(context.as_ref());
                                                    }
                                                    extended.clear_portals_if_idle(context);
                                                    write_error(
                                                        socket,
                                                        "ERROR",
                                                        "57014",
                                                        "Query execution was interrupted",
                                                    )?;
                                                    context
                                                        .finish_protocol_response(Duration::ZERO);
                                                    return Ok(false);
                                                }
                                                for (tag, body) in &utility_notices {
                                                    write_message(socket, *tag, body)?;
                                                }
                                                let pre_record_success =
                                                    matches!(command, "COMMIT" | "ROLLBACK");
                                                if pre_record_success {
                                                    extended.session.record_success(
                                                        Some(command),
                                                        context.as_ref(),
                                                    );
                                                    extended.clear_portals_if_idle(context);
                                                    for (tag, body) in extended
                                                        .session
                                                        .take_parameter_statuses()
                                                    {
                                                        write_message(socket, tag, &body)?;
                                                    }
                                                }
                                                let started = std::time::Instant::now();
                                                let response = if results.len() == 1 {
                                                    match crate::pg_result::interval_style(
                                                        &results[0],
                                                        context.as_ref(),
                                                    ) {
                                                        Ok(style) => {
                                                            crate::pg_result::write_result_observed(
                                                                socket,
                                                                &results[0],
                                                                command,
                                                                style,
                                                                &self.result_tracker,
                                                                Some(&cancel),
                                                                Some(&self.stopped),
                                                                exec_duration,
                                                                query_started,
                                                            )
                                                        }
                                                        Err(err) => Err(io::Error::other(err)),
                                                    }
                                                } else {
                                                    write_error(
                                                        socket,
                                                        "ERROR",
                                                        "0A000",
                                                        "unsupported result multiplicity",
                                                    )
                                                };
                                                for result in &results {
                                                    if let Some(lifecycle) =
                                                        &result.response_lifecycle
                                                    {
                                                        lifecycle
                                                            .add_write_duration(started.elapsed());
                                                        lifecycle.finish();
                                                    }
                                                }
                                                if let Err(error) = response {
                                                    if crate::pg_result::is_send_cancelled_error(
                                                        &error,
                                                    ) {
                                                        if self.stopped.load(Ordering::Acquire)
                                                            || !socket.is_peer_alive()
                                                        {
                                                            drop(_active_query);
                                                            context.finish_protocol_response(
                                                                Duration::ZERO,
                                                            );
                                                            socket.mark_framing_broken();
                                                            return Ok(true);
                                                        }
                                                        extended
                                                            .session
                                                            .record_error(context.as_ref());
                                                        extended.clear_portals_if_idle(context);
                                                        write_error(
                                                            socket,
                                                            "ERROR",
                                                            "57014",
                                                            "Query execution was interrupted",
                                                        )?;
                                                    } else if error.kind()
                                                        == io::ErrorKind::InvalidData
                                                    {
                                                        extended
                                                            .session
                                                            .record_error(context.as_ref());
                                                        extended.clear_portals_if_idle(context);
                                                        write_error(
                                                            socket,
                                                            "ERROR",
                                                            crate::pg_result::encoding_sqlstate(
                                                                &error,
                                                            ),
                                                            &error.to_string(),
                                                        )?;
                                                    } else {
                                                        drop(_active_query);
                                                        context.finish_protocol_response(
                                                            Duration::ZERO,
                                                        );
                                                        socket.mark_framing_broken();
                                                        return Err(error);
                                                    }
                                                } else if !pre_record_success {
                                                    extended.session.record_success(
                                                        Some(command),
                                                        context.as_ref(),
                                                    );
                                                    extended.clear_portals_if_idle(context);
                                                    for (tag, body) in
                                                        extended.session.take_parameter_statuses()
                                                    {
                                                        write_message(socket, tag, &body)?;
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                if !socket.is_peer_alive() {
                                                    drop(_active_query);
                                                    context
                                                        .finish_protocol_response(Duration::ZERO);
                                                    socket.mark_framing_broken();
                                                    return Ok(true);
                                                }
                                                if matches!(sqlstate(&error), "42703" | "42P01")
                                                    && let Some(query) = catalog
                                                        .as_ref()
                                                        .ok()
                                                        .and_then(|q| q.as_ref())
                                                    && query.describes_identity_lookup_error()
                                                {
                                                    let m = query.metadata();
                                                    let result = crate::conn::QueryResult {
                                                        columns: m.columns,
                                                        native_types: m.native_types,
                                                        catalog_column_origins: m
                                                            .catalog_column_origins,
                                                        ..Default::default()
                                                    };
                                                    let messages = crate::pg_result::encode_formats(
                                                        &result,
                                                        command,
                                                        &[],
                                                    )
                                                    .map_err(io::Error::other)?;
                                                    write_message(
                                                        socket,
                                                        messages[0].0,
                                                        &messages[0].1,
                                                    )?;
                                                }
                                                if committed_before_cancel {
                                                    extended.session.record_success(
                                                        Some(command),
                                                        context.as_ref(),
                                                    );
                                                    for (tag, body) in
                                                        extended.session.take_parameter_statuses()
                                                    {
                                                        write_message(socket, tag, &body)?;
                                                    }
                                                } else {
                                                    extended
                                                        .session
                                                        .record_error(context.as_ref());
                                                }
                                                extended.clear_portals_if_idle(context);
                                                if let Some(hint) = temporal_error_hint(&error) {
                                                    write_function_error(
                                                        socket,
                                                        sqlstate(&error),
                                                        &error.to_string(),
                                                        None,
                                                        Some(hint),
                                                    )?;
                                                } else if let Some(detail) =
                                                    temporal_error_detail(&error)
                                                {
                                                    write_error_detail(
                                                        socket,
                                                        sqlstate(&error),
                                                        &error.to_string(),
                                                        detail,
                                                    )?;
                                                } else if let crate::conn::ConnError::PgFunction(
                                                    function,
                                                ) = &error
                                                {
                                                    let position =
                                                        function.position.and_then(|offset| {
                                                            original_sql.get(..offset).map(
                                                                |prefix| {
                                                                    prefix.chars().count() + 1
                                                                },
                                                            )
                                                        });
                                                    write_function_error_with_severity(
                                                        socket,
                                                        "ERROR",
                                                        function.state,
                                                        &function.message,
                                                        position,
                                                        function.hint,
                                                        function.detail,
                                                    )?;
                                                } else if matches!(
                                                    &error,
                                                    crate::conn::ConnError::PgArray(_)
                                                ) {
                                                    let position = match &error {
                                                        crate::conn::ConnError::PgArray(array) => {
                                                            array.position.and_then(|offset| {
                                                                original_sql.get(..offset).map(
                                                                    |prefix| {
                                                                        prefix.chars().count() + 1
                                                                    },
                                                                )
                                                            })
                                                        }
                                                        _ => None,
                                                    };
                                                    write_sql_error(
                                                        socket,
                                                        sqlstate(&error),
                                                        &error.to_string(),
                                                        original_sql,
                                                        position,
                                                    )?;
                                                } else {
                                                    write_error(
                                                        socket,
                                                        "ERROR",
                                                        sqlstate(&error),
                                                        &error.to_string(),
                                                    )?;
                                                }
                                            }
                                        }
                                        drop(_active_query);
                                        context.finish_protocol_response(Duration::ZERO);
                                        Ok(false)
                                    },
                                ) {
                                    Ok(res) => res?,
                                    Err(QueryExecutionError::Io(err)) => return Err(err),
                                    Err(QueryExecutionError::ActiveLimitExceeded) => {
                                        extended.session.record_error(context.as_ref());
                                        extended.clear_portals_if_idle(&context);
                                        write_error(
                                            socket,
                                            "ERROR",
                                            "53300",
                                            "too many active executing queries",
                                        )?;
                                        write_message(
                                            socket,
                                            b'Z',
                                            &[extended
                                                .session
                                                .transaction_status(context.as_ref())],
                                        )?;
                                        continue;
                                    }
                                };
                                if should_terminate {
                                    return Ok(true);
                                }
                            }
                            Err((state, message)) => {
                                extended.session.record_error(context.as_ref());
                                if let Some(detail) = extended.session.error_detail {
                                    write_function_error_with_severity(
                                        socket,
                                        "ERROR",
                                        state,
                                        &message,
                                        extended.session.relation_error_position,
                                        extended.session.function_error_hint,
                                        Some(detail),
                                    )?;
                                } else if let Some(hint) = extended.session.function_error_hint {
                                    write_function_error(
                                        socket,
                                        state,
                                        &message,
                                        extended.session.relation_error_position,
                                        Some(hint),
                                    )?;
                                } else {
                                    write_sql_error(
                                        socket,
                                        state,
                                        &message,
                                        sql,
                                        extended.session.relation_error_position,
                                    )?;
                                }
                            }
                        }
                    } else {
                        extended.session.record_error(context.as_ref());
                        write_error(
                            socket,
                            "ERROR",
                            "08P01",
                            "Query must contain one UTF-8 terminated string",
                        )?;
                    }
                    write_message(
                        socket,
                        b'Z',
                        &[extended.session.transaction_status(context.as_ref())],
                    )?;
                    continue;
                }
                // Extended-query codecs are installed by subsequent tasks.
                write_error(
                    socket,
                    "ERROR",
                    "0A000",
                    "PostgreSQL command is not supported in this phase",
                )?;
                if tag == b'Q' || tag == b'S' {
                    write_message(
                        socket,
                        b'Z',
                        if context.in_transaction() { b"T" } else { b"I" },
                    )?;
                }
            }
        })();
        self.pending_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        {
            // A rejected wrapped identity must not unregister its live owner.
            let mut registry = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if registry
                .get(&pid)
                .is_some_and(|entry| entry.connection_id == id)
            {
                registry.remove(&pid);
            }
        }
        context.set_connection_alive_probe(None);
        context.set_pg_result_tracker(None);
        let _ = context.close();
        self.record_context_closed();
        admission.release();
        result.map(|_| ())
    }
    pub(crate) fn cancel(&self, pid: u32, key: &[u8]) {
        let mut cancelled = false;
        {
            let active = self.active.lock().unwrap();
            if let Some(entry) = active.get(&pid) {
                if is_valid_cancel_secret_len(entry.protocol_version, key.len())
                    && key.len() == entry.key.len()
                    && key
                        .iter()
                        .zip(&entry.key)
                        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
                        == 0
                    && entry.executing
                {
                    entry.catalog_cancel.cancel();
                    entry.context.cancel();
                    cancelled = true;
                }
            }
        }
        if cancelled {
            self.result_tracker.wake_pending_send_waiters();
        }
    }
    /// A simple Query owns one implicit transaction across its ordinary DML.
    /// Parse the complete input first, using parser-owned statement text so
    /// semicolons in literals/comments never become protocol boundaries.
    fn query_block(
        &self,
        socket: &mut PgTransport,
        pid: u32,
        sql: &str,
        context: &Arc<dyn TiDBContext>,
        session: &mut crate::pg_session::PgSession,
    ) -> io::Result<bool> {
        use astersql_parser_ast as ast;
        if !sql.contains(';') {
            return Ok(false);
        }
        let Ok((statements, _)) =
            astersql_parser::Parser::with_dialect(ast::SqlDialect::PostgreSQL).ParseSQL(sql, &[])
        else {
            // The existing single-query path owns syntax diagnostics, and
            // parses the full input before executing any statement.
            return Ok(false);
        };
        if statements.len() < 2 {
            return Ok(false);
        }
        if !statements.iter().all(|statement| {
            let node = statement.as_any();
            node.is::<ast::SelectStmt>()
                || node.is::<ast::SetOprStmt>()
                || node.is::<ast::InsertStmt>()
                || node.is::<ast::UpdateStmt>()
                || node.is::<ast::DeleteStmt>()
        }) {
            // Transaction-control, DDL and COPY mixtures retain their existing
            // unsupported boundary; they must not implicitly commit a prefix.
            return Ok(false);
        }
        match self.try_with_query(pid, |context| {
            if let Err((state, message)) = session.check_transaction_command(None, context.as_ref())
            {
                write_error(socket, "ERROR", state, &message)?;
                write_message(
                    socket,
                    b'Z',
                    &[session.transaction_status(context.as_ref())],
                )?;
                return Ok(true);
            }
            let implicit = !context.in_transaction();
            // Also roll back on transport/encoding failures. Only the Query's
            // own implicit block may be ended here; explicit blocks retain E.
            struct Block<'a> {
                context: &'a dyn TiDBContext,
                rollback: bool,
            }
            impl Drop for Block<'_> {
                fn drop(&mut self) {
                    if self.rollback {
                        // Clear any active query cancellation signal before running
                        // the internal cleanup rollback so cancellation of the block
                        // does not abort its own rollback.
                        self.context.finish_query_cancellation();
                        if self
                            .context
                            .execute_query("ROLLBACK", false, &CancellationToken::new())
                            .is_err()
                        {
                            eprintln!("PostgreSQL Query block cleanup rollback failed");
                        }
                    }
                }
            }
            let mut block = Block {
                context: context.as_ref(),
                rollback: implicit,
            };
            let cancel = self.catalog_cancel(pid);
            let execute = |sql: &str| context.execute_query(sql, false, &CancellationToken::new());
            if implicit {
                if let Err(error) = execute("BEGIN") {
                    write_error(socket, "ERROR", sqlstate(&error), &error.to_string())?;
                    drop(block);
                    write_message(
                        socket,
                        b'Z',
                        &[session.transaction_status(context.as_ref())],
                    )?;
                    return Ok(true);
                }
            }
            let mut failed = false;
            let mut cumulative_output_bytes = 0usize;
            for statement in statements {
                let original = statement.Text();
                let result = (|| {
                    let source = crate::pg_sql::query_statement_text(&original)?;
                    let sql = crate::pg_name::adapt(source, context.as_ref(), session)?;
                    let sql = crate::pg_sql::adapt_with_session(&sql, context.as_ref(), session)?;
                    let sql =
                        crate::pg_result::adapt_session_query(&sql, self.startup_epoch_micros)?;
                    let command = crate::pg_result::command(&sql)?
                        .ok_or(("XX000", "missing statement command".into()))?;
                    if command == "INSERT" {
                        crate::pg_extended::conflict_plan(&sql, context.as_ref(), true)?;
                    }
                    let query_started = Instant::now();
                    let active_query = self.result_tracker.begin_query();
                    let _alive_probe = PgAliveProbeGuard::install(context.as_ref(), socket, true);
                    let results = context
                        .execute_query(&sql, false, &cancel)
                        .map_err(|error| (sqlstate(&error), error.to_string()))?;
                    drop(_alive_probe);
                    if cancel.is_cancelled() {
                        for item in &results {
                            if let Some(lifecycle) = &item.response_lifecycle {
                                lifecycle.finish();
                            }
                        }
                        return Err(("57014", "Query execution was interrupted".into()));
                    }
                    let exec_duration = query_started.elapsed();
                    if results.len() != 1 {
                        for item in &results {
                            if let Some(lifecycle) = &item.response_lifecycle {
                                lifecycle.finish();
                            }
                        }
                        return Err(("0A000", "unsupported result multiplicity".into()));
                    }
                    let style = crate::pg_result::interval_style(&results[0], context.as_ref())
                        .map_err(|error| {
                            if let Some(lifecycle) = &results[0].response_lifecycle {
                                lifecycle.finish();
                            }
                            (sqlstate(&error), error.to_string())
                        })?;
                    Ok((
                        command,
                        results,
                        style,
                        active_query,
                        query_started,
                        exec_duration,
                    ))
                })();
                match result {
                    Ok((command, results, style, active_query, query_started, exec_duration)) => {
                        if !socket.is_peer_alive() {
                            for item in &results {
                                if let Some(lifecycle) = &item.response_lifecycle {
                                    lifecycle.finish();
                                }
                            }
                            drop(active_query);
                            drop(block);
                            socket.mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "peer disconnected during query block",
                            ));
                        }
                        let started = std::time::Instant::now();
                        let response = crate::pg_result::write_result_observed_with_cumulative_budget(
                            socket,
                            &results[0],
                            command,
                            style,
                            &self.result_tracker,
                            Some(&cancel),
                            Some(&self.stopped),
                            &mut cumulative_output_bytes,
                            exec_duration,
                            query_started,
                        );
                        let write_elapsed = started.elapsed();
                        for item in &results {
                            if let Some(lifecycle) = &item.response_lifecycle {
                                lifecycle.add_write_duration(write_elapsed);
                                lifecycle.finish();
                            }
                        }
                        drop(active_query);
                        if let Err(error) = response {
                            if crate::pg_result::is_send_cancelled_error(&error) {
                                if self.stopped.load(Ordering::Acquire)
                                    || !socket.is_peer_alive()
                                {
                                    drop(block);
                                    socket.mark_framing_broken();
                                    return Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "peer disconnected during query block",
                                    ));
                                }
                                session.record_error(context.as_ref());
                                write_error(
                                    socket,
                                    "ERROR",
                                    "57014",
                                    "Query execution was interrupted",
                                )?;
                                failed = true;
                                break;
                            }
                            if error.kind() == io::ErrorKind::InvalidData {
                                session.record_error(context.as_ref());
                                let state = crate::pg_result::encoding_sqlstate(&error);
                                if state == "54000" {
                                    write_error(socket, "ERROR", state, &error.to_string())?;
                                } else {
                                    write_sql_error(
                                        socket,
                                        state,
                                        &error.to_string(),
                                        &original,
                                        None,
                                    )?;
                                }
                                failed = true;
                                break;
                            }
                            socket.mark_framing_broken();
                            return Err(error);
                        }
                    }
                    Err((state, message)) => {
                        if !socket.is_peer_alive() {
                            drop(block);
                            socket.mark_framing_broken();
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "peer disconnected during query block",
                            ));
                        }
                        session.record_error(context.as_ref());
                        if state == "54000" {
                            write_error(socket, "ERROR", state, &message)?;
                        } else {
                            write_sql_error(socket, state, &message, &original, None)?;
                        }
                        failed = true;
                        break;
                    }
                }
            }
            if implicit {
                if failed {
                    context.finish_query_cancellation();
                }
                let end = if failed { "ROLLBACK" } else { "COMMIT" };
                match execute(end) {
                    Ok(_) => {
                        block.rollback = false;
                        session.record_success(Some(end), context.as_ref());
                        for (tag, body) in session.take_parameter_statuses() {
                            write_message(socket, tag, &body)?;
                        }
                    }
                    Err(error) => {
                        session.record_error(context.as_ref());
                        write_error(socket, "ERROR", sqlstate(&error), &error.to_string())?;
                        // Do not report a reusable session after a transaction
                        // boundary failure; Drop still attempts rollback.
                        return Err(io::Error::other(
                            "could not finish PostgreSQL Query transaction",
                        ));
                    }
                }
            }
            drop(block);
            write_message(
                socket,
                b'Z',
                &[session.transaction_status(context.as_ref())],
            )?;
            Ok(true)
        }) {
            Ok(res) => res,
            Err(QueryExecutionError::Io(err)) => Err(err),
            Err(QueryExecutionError::ActiveLimitExceeded) => {
                session.record_error(context.as_ref());
                write_error(
                    socket,
                    "ERROR",
                    "53300",
                    "too many active executing queries",
                )?;
                write_message(
                    socket,
                    b'Z',
                    &[session.transaction_status(context.as_ref())],
                )?;
                Ok(true)
            }
        }
    }

    /// Execute a multi-statement Simple Query (`Q`) containing at least one
    /// `COPY` (or `START_REPLICATION`) directive. Parses and validates every
    /// statement upfront before executing any prefix; manages one implicit
    /// transaction across the batch when starting idle (or respects explicit
    /// `BEGIN`/`COMMIT`/`ROLLBACK`); stops immediately on error; propagates
    /// COPY IN tail discard and Terminate; and emits `ReadyForQuery` (`Z`)
    /// exactly once at the end of the `Q` string.
    fn copy_query_block(
        &self,
        socket: &mut PgTransport,
        pid: u32,
        sql: &str,
        context: &Arc<dyn TiDBContext>,
        session: &mut crate::pg_session::PgSession,
        discard_copy_in_tail: &mut bool,
    ) -> io::Result<CopyBlockOutcome> {
        let statements = match crate::pg_sql::split_copy_multi_statements(sql) {
            Ok(Some(statements)) => statements,
            Ok(None) => return Ok(CopyBlockOutcome::NotApplicable),
            Err(error) => {
                session.record_error(context.as_ref());
                let status = session.transaction_status(context.as_ref());
                write_error_position(
                    socket,
                    "ERROR",
                    error.state,
                    &error.message,
                    error.pg_position(sql),
                )?;
                write_message(socket, b'Z', &[status])?;
                return Ok(CopyBlockOutcome::Handled);
            }
        };

        match self.try_with_query(pid, |context| -> io::Result<CopyBlockOutcome> {
            let cancel = self.catalog_cancel(pid);

            enum PlannedCopyBlockStmt<'a> {
                Copy {
                    stmt: crate::pg_copy::CopyStatement,
                    text: &'a str,
                },
                Session {
                    query: crate::pg_session::SessionQuery,
                    text: &'a str,
                    start: usize,
                },
                Catalog {
                    text: &'a str,
                    start: usize,
                    temporal_diagnostics: Vec<(u8, Vec<u8>)>,
                },
                Sql {
                    text: &'a str,
                    start: usize,
                    command: &'static str,
                    temporal_diagnostics: Vec<(u8, Vec<u8>)>,
                },
            }

            let mut planned = Vec::with_capacity(statements.len());
            for part in &statements {
                let prefix_chars = sql[..part.start].chars().count();
                match crate::pg_sql::parse_copy_directive(part.text) {
                    Ok(Some(directive)) => {
                        match crate::pg_copy::validate_simple_copy_open(&directive) {
                            Ok(stmt) => {
                                planned.push(PlannedCopyBlockStmt::Copy {
                                    stmt: stmt.clone(),
                                    text: part.text,
                                });
                            }
                            Err(error) => {
                                let position = error
                                    .pg_position(part.text)
                                    .map(|pos| prefix_chars + pos);
                                session.record_error(context.as_ref());
                                write_error_position(
                                    socket,
                                    "ERROR",
                                    error.state,
                                    &error.message,
                                    position,
                                )?;
                                write_message(
                                    socket,
                                    b'Z',
                                    &[session.transaction_status(context.as_ref())],
                                )?;
                                return Ok(CopyBlockOutcome::Handled);
                            }
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let position = error
                            .pg_position(part.text)
                            .map(|pos| prefix_chars + pos);
                        session.record_error(context.as_ref());
                        write_error_position(
                            socket,
                            "ERROR",
                            error.state,
                            &error.message,
                            position,
                        )?;
                        write_message(
                            socket,
                            b'Z',
                            &[session.transaction_status(context.as_ref())],
                        )?;
                        return Ok(CopyBlockOutcome::Handled);
                    }
                }

                match crate::pg_session::SessionQuery::parse(part.text) {
                    Ok(Some(query)) => {
                        planned.push(PlannedCopyBlockStmt::Session {
                            query,
                            text: part.text,
                            start: part.start,
                        });
                        continue;
                    }
                    Ok(None) => {}
                    Err((state, message)) => {
                        session.record_error(context.as_ref());
                        write_error(socket, "ERROR", state, &message)?;
                        write_message(
                            socket,
                            b'Z',
                            &[session.transaction_status(context.as_ref())],
                        )?;
                        return Ok(CopyBlockOutcome::Handled);
                    }
                }

                let temporal_diagnostics =
                    match crate::pg_result::time_precision_diagnostics(part.text) {
                        Ok(diags) => diags,
                        Err((state, message)) => {
                            session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            write_message(
                                socket,
                                b'Z',
                                &[session.transaction_status(context.as_ref())],
                            )?;
                            return Ok(CopyBlockOutcome::Handled);
                        }
                    };

                match crate::pg_catalog::CatalogQuery::parse_session(
                    part.text,
                    context.as_ref(),
                    session,
                ) {
                    Ok(Some(_)) => {
                        planned.push(PlannedCopyBlockStmt::Catalog {
                            text: part.text,
                            start: part.start,
                            temporal_diagnostics,
                        });
                        continue;
                    }
                    Ok(None) => {}
                    Err((state, message)) => {
                        session.record_error(context.as_ref());
                        write_error(socket, "ERROR", state, &message)?;
                        write_message(
                            socket,
                            b'Z',
                            &[session.transaction_status(context.as_ref())],
                        )?;
                        return Ok(CopyBlockOutcome::Handled);
                    }
                }

                let syntax_check =
                    crate::pg_sql::adapt_with_session(part.text, context.as_ref(), session)
                        .and_then(|adapted| {
                            crate::pg_result::adapt_session_query(
                                &adapted,
                                self.startup_epoch_micros,
                            )
                            .map(|s| s.into_owned())
                        })
                        .and_then(|adapted| crate::pg_result::command(&adapted));

                match syntax_check {
                    Ok(Some(command)) => {
                        planned.push(PlannedCopyBlockStmt::Sql {
                            text: part.text,
                            start: part.start,
                            command,
                            temporal_diagnostics,
                        });
                    }
                    Ok(None) => {}
                    Err((state, message)) => {
                        session.record_error(context.as_ref());
                        let position = if state == "42601" {
                            let mut parser = astersql_parser::Parser::with_dialect(
                                astersql_parser_ast::SqlDialect::PostgreSQL,
                            );
                            if parser.ParseSQL(part.text, &[]).is_err() {
                                parser
                                    .PostgreSQLSyntaxErrorPosition()
                                    .map(|pos| prefix_chars + pos)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        write_error_position(socket, "ERROR", state, &message, position)?;
                        write_message(
                            socket,
                            b'Z',
                            &[session.transaction_status(context.as_ref())],
                        )?;
                        return Ok(CopyBlockOutcome::Handled);
                    }
                }
            }

            if planned.is_empty() {
                write_message(socket, b'I', &[])?;
                write_message(
                    socket,
                    b'Z',
                    &[session.transaction_status(context.as_ref())],
                )?;
                return Ok(CopyBlockOutcome::Handled);
            }

            #[derive(Clone, Copy, PartialEq, Eq)]
            enum MultiStmtTxState {
                Idle,
                Implicit,
                Explicit,
            }

            struct Block<'a> {
                context: &'a dyn TiDBContext,
                rollback: bool,
            }
            impl Drop for Block<'_> {
                fn drop(&mut self) {
                    if self.rollback {
                        // Clear any active query cancellation signal before running
                        // the internal cleanup rollback so cancellation of the block
                        // does not abort its own rollback.
                        self.context.finish_query_cancellation();
                        if self
                            .context
                            .execute_query("ROLLBACK", false, &CancellationToken::new())
                            .is_err()
                        {
                            eprintln!("PostgreSQL COPY Query block cleanup rollback failed");
                        }
                    }
                }
            }

            let mut tx_state = if context.in_transaction() {
                MultiStmtTxState::Explicit
            } else {
                MultiStmtTxState::Idle
            };
            let mut block = Block {
                context: context.as_ref(),
                rollback: false,
            };

            let ensure_implicit = |tx_state: &mut MultiStmtTxState,
                                   block: &mut Block<'_>,
                                   session: &mut crate::pg_session::PgSession,
                                   socket: &mut PgTransport|
             -> io::Result<bool> {
                if *tx_state != MultiStmtTxState::Idle {
                    return Ok(true);
                }
                match context.execute_query("BEGIN", false, &cancel) {
                    Ok(_) => {
                        *tx_state = MultiStmtTxState::Implicit;
                        block.rollback = true;
                        session.record_success(Some("BEGIN"), context.as_ref());
                        Ok(true)
                    }
                    Err(error) => {
                        session.record_error(context.as_ref());
                        write_error(socket, "ERROR", sqlstate(&error), &error.to_string())?;
                        Ok(false)
                    }
                }
            };

            let mut failed = false;
            let mut cumulative_output_bytes = 0usize;
            for stmt in planned {
                session.relation_error_position = None;
                session.function_error_hint = None;
                session.error_detail = None;

                if self.stopped.load(Ordering::Acquire) {
                    return Ok(CopyBlockOutcome::Terminate);
                }
                if cancel.is_cancelled() {
                    session.record_error(context.as_ref());
                    write_error(
                        socket,
                        "ERROR",
                        "57014",
                        "canceling statement due to user request",
                    )?;
                    failed = true;
                    break;
                }

                match stmt {
                    PlannedCopyBlockStmt::Copy { stmt, text } => {
                        if !ensure_implicit(&mut tx_state, &mut block, session, socket)? {
                            failed = true;
                            break;
                        }
                        if let Err((state, message)) =
                            session.check_transaction_command(Some("COPY"), context.as_ref())
                        {
                            session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            failed = true;
                            break;
                        }
                        let outcome = match stmt.direction {
                            crate::pg_copy::CopyDirection::From => {
                                crate::pg_copy::execute_copy_in(
                                    socket,
                                    text,
                                    &stmt,
                                    context.as_ref(),
                                    session,
                                    &cancel,
                                    Some(&self.stopped),
                                    &self.copy_in_tracker,
                                )?
                            }
                            crate::pg_copy::CopyDirection::To => {
                                let _alive_probe =
                                    PgAliveProbeGuard::install(context.as_ref(), socket, true);
                                crate::pg_copy::execute_copy_out(
                                    socket,
                                    text,
                                    &stmt,
                                    context.as_ref(),
                                    session,
                                    &cancel,
                                    Some(&self.stopped),
                                    self.startup_epoch_micros,
                                    &self.copy_out_tracker,
                                )?
                            }
                        };
                        match outcome {
                            crate::pg_copy::CopyExecutionOutcome::Completed { .. } => {
                                session.record_success(Some("COPY"), context.as_ref());
                                context.finish_protocol_response(Duration::ZERO);
                            }
                            crate::pg_copy::CopyExecutionOutcome::Failed { discard_tail } => {
                                session.record_error(context.as_ref());
                                *discard_copy_in_tail = discard_tail;
                                context.finish_protocol_response(Duration::ZERO);
                                failed = true;
                                break;
                            }
                            crate::pg_copy::CopyExecutionOutcome::Terminate => {
                                return Ok(CopyBlockOutcome::Terminate);
                            }
                        }
                    }
                    PlannedCopyBlockStmt::Session { query, text, start } => {
                        let prefix_chars = sql[..start].chars().count();
                        if let crate::pg_session::SessionQuery::BeginTransaction {
                            read_only, ..
                        } = &query
                        {
                            match tx_state {
                                MultiStmtTxState::Explicit => {
                                    if let Err((state, message)) = session
                                        .check_transaction_command(Some("BEGIN"), context.as_ref())
                                    {
                                        session.record_error(context.as_ref());
                                        write_error(socket, "ERROR", state, &message)?;
                                        failed = true;
                                        break;
                                    }
                                    if let Some(messages) =
                                        session.repeated_begin("BEGIN", context.as_ref())
                                    {
                                        for (tag, body) in messages {
                                            write_message(socket, tag, &body)?;
                                        }
                                    }
                                }
                                MultiStmtTxState::Implicit => {
                                    tx_state = MultiStmtTxState::Explicit;
                                    block.rollback = false;
                                    session.set_transaction_read_only(*read_only);
                                    session.record_success(Some("BEGIN"), context.as_ref());
                                    write_message(socket, b'C', b"BEGIN\0")?;
                                }
                                MultiStmtTxState::Idle => {
                                    match session.execute(&query, context.as_ref()) {
                                        Ok(_) => {
                                            tx_state = MultiStmtTxState::Explicit;
                                            block.rollback = false;
                                            for (tag, body) in session.take_parameter_statuses() {
                                                write_message(socket, tag, &body)?;
                                            }
                                            write_message(socket, b'C', b"BEGIN\0")?;
                                        }
                                        Err(error) => {
                                            session.record_error(context.as_ref());
                                            write_query_conn_error(
                                                socket,
                                                &error,
                                                text,
                                                prefix_chars,
                                            )?;
                                            failed = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        if !ensure_implicit(&mut tx_state, &mut block, session, socket)? {
                            failed = true;
                            break;
                        }
                        if let Err((state, message)) = session.check_session_transaction_command(
                            Some(query.command()),
                            Some(&query),
                            context.as_ref(),
                        ) {
                            session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            failed = true;
                            break;
                        }
                        for (tag, body) in query.notices(context.as_ref()) {
                            write_message(socket, tag, &body)?;
                        }
                        match session.execute(&query, context.as_ref()) {
                            Ok(result) => {
                                for (tag, body) in session.take_database_notices() {
                                    write_message(socket, tag, &body)?;
                                }
                                for (tag, body) in session.take_parameter_statuses() {
                                    write_message(socket, tag, &body)?;
                                }
                                let style =
                                    match crate::pg_result::interval_style(&result, context.as_ref())
                                    {
                                        Ok(style) => style,
                                        Err(error) => {
                                            session.record_error(context.as_ref());
                                            write_query_conn_error(
                                                socket,
                                                &error,
                                                text,
                                                prefix_chars,
                                            )?;
                                            failed = true;
                                            break;
                                        }
                                    };
                                if let Err(error) =
                                    crate::pg_result::write_result_with_cumulative_budget(
                                        socket,
                                        &result,
                                        query.command(),
                                        style,
                                        self.result_tracker.output_bounds_budget(),
                                        &mut cumulative_output_bytes,
                                        self.result_tracker.cumulative_output_budget(),
                                        Some(self.result_tracker.as_ref()),
                                    )
                                {
                                    if error.kind() == io::ErrorKind::InvalidData {
                                        session.record_error(context.as_ref());
                                        write_error(
                                            socket,
                                            "ERROR",
                                            crate::pg_result::encoding_sqlstate(&error),
                                            &error.to_string(),
                                        )?;
                                        failed = true;
                                        break;
                                    }
                                    socket.mark_framing_broken();
                                    return Err(error);
                                }
                                context.finish_protocol_response(Duration::ZERO);
                            }
                            Err(error) => {
                                if matches!(
                                    query,
                                    crate::pg_session::SessionQuery::Sequence(_, Some(_))
                                ) && matches!(
                                    sqlstate(&error),
                                    "55000" | "2200H" | "22003" | "42501" | "42809"
                                ) {
                                    let m = query.metadata();
                                    let result = crate::conn::QueryResult {
                                        columns: m.columns,
                                        native_types: m.native_types,
                                        column_origins: m.column_origins,
                                        catalog_column_origins: m.catalog_column_origins,
                                        ..Default::default()
                                    };
                                    let messages = crate::pg_result::encode_formats(
                                        &result,
                                        query.command(),
                                        &[],
                                    )
                                    .map_err(io::Error::other)?;
                                    write_message(socket, messages[0].0, &messages[0].1)?;
                                }
                                session.record_error(context.as_ref());
                                write_query_conn_error(socket, &error, text, prefix_chars)?;
                                failed = true;
                                break;
                            }
                        }
                    }
                    PlannedCopyBlockStmt::Catalog {
                        text,
                        start,
                        temporal_diagnostics,
                    } => {
                        let prefix_chars = sql[..start].chars().count();
                        if !ensure_implicit(&mut tx_state, &mut block, session, socket)? {
                            failed = true;
                            break;
                        }
                        for (tag, body) in &temporal_diagnostics {
                            write_message(socket, *tag, body)?;
                        }
                        if let Err((state, message)) =
                            session.check_transaction_command(Some("SELECT"), context.as_ref())
                        {
                            session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            failed = true;
                            break;
                        }
                        let catalog = match crate::pg_catalog::CatalogQuery::parse_session(
                            text,
                            context.as_ref(),
                            session,
                        ) {
                            Ok(Some(catalog)) => catalog,
                            Ok(None) => {
                                session.record_error(context.as_ref());
                                write_error(
                                    socket,
                                    "ERROR",
                                    "XX000",
                                    "missing catalog query plan",
                                )?;
                                failed = true;
                                break;
                            }
                            Err((state, message)) => {
                                session.record_error(context.as_ref());
                                write_session_adapt_error(
                                    socket,
                                    state,
                                    &message,
                                    text,
                                    prefix_chars,
                                    session,
                                )?;
                                failed = true;
                                break;
                            }
                        };
                        let catalog_result = catalog.execute(context.as_ref(), &cancel);
                        let catalog_result = if catalog_result.is_ok() && cancel.is_cancelled() {
                            Err(crate::conn::ConnError::Session(
                                "Query execution was interrupted".to_owned(),
                            ))
                        } else {
                            catalog_result
                        };
                        match catalog_result {
                            Ok(result) => {
                                session.record_success(Some("SELECT"), context.as_ref());
                                for (tag, body) in session.take_parameter_statuses() {
                                    write_message(socket, tag, &body)?;
                                }
                                let style =
                                    match crate::pg_result::interval_style(&result, context.as_ref())
                                    {
                                        Ok(style) => style,
                                        Err(error) => {
                                            if let Some(lifecycle) = &result.response_lifecycle {
                                                lifecycle.finish();
                                            }
                                            session.record_error(context.as_ref());
                                            write_query_conn_error(
                                                socket,
                                                &error,
                                                text,
                                                prefix_chars,
                                            )?;
                                            failed = true;
                                            break;
                                        }
                                    };
                                let started = std::time::Instant::now();
                                let response =
                                    crate::pg_result::write_result_with_cumulative_budget(
                                        socket,
                                        &result,
                                        "SELECT",
                                        style,
                                        self.result_tracker.output_bounds_budget(),
                                        &mut cumulative_output_bytes,
                                        self.result_tracker.cumulative_output_budget(),
                                        Some(self.result_tracker.as_ref()),
                                    );
                                if let Some(lifecycle) = &result.response_lifecycle {
                                    lifecycle.add_write_duration(started.elapsed());
                                    lifecycle.finish();
                                }
                                if let Err(error) = response {
                                    if error.kind() == io::ErrorKind::InvalidData {
                                        session.record_error(context.as_ref());
                                        write_error(
                                            socket,
                                            "ERROR",
                                            crate::pg_result::encoding_sqlstate(&error),
                                            &error.to_string(),
                                        )?;
                                        failed = true;
                                        break;
                                    }
                                    socket.mark_framing_broken();
                                    return Err(error);
                                }
                                context.finish_protocol_response(Duration::ZERO);
                            }
                            Err(error) => {
                                if matches!(sqlstate(&error), "42703" | "42P01")
                                    && catalog.describes_identity_lookup_error()
                                {
                                    let m = catalog.metadata();
                                    let result = crate::conn::QueryResult {
                                        columns: m.columns,
                                        native_types: m.native_types,
                                        catalog_column_origins: m.catalog_column_origins,
                                        ..Default::default()
                                    };
                                    let messages =
                                        crate::pg_result::encode_formats(&result, "SELECT", &[])
                                            .map_err(io::Error::other)?;
                                    write_message(socket, messages[0].0, &messages[0].1)?;
                                }
                                session.record_error(context.as_ref());
                                write_query_conn_error(socket, &error, text, prefix_chars)?;
                                context.finish_protocol_response(Duration::ZERO);
                                failed = true;
                                break;
                            }
                        }
                    }
                    PlannedCopyBlockStmt::Sql {
                        text,
                        start,
                        command,
                        temporal_diagnostics,
                    } => {
                        let prefix_chars = sql[..start].chars().count();
                        if command == "BEGIN" {
                            match tx_state {
                                MultiStmtTxState::Explicit => {
                                    if let Err((state, message)) = session
                                        .check_transaction_command(Some("BEGIN"), context.as_ref())
                                    {
                                        session.record_error(context.as_ref());
                                        write_error(socket, "ERROR", state, &message)?;
                                        failed = true;
                                        break;
                                    }
                                    if let Some(messages) =
                                        session.repeated_begin("BEGIN", context.as_ref())
                                    {
                                        for (tag, body) in messages {
                                            write_message(socket, tag, &body)?;
                                        }
                                    }
                                }
                                MultiStmtTxState::Implicit => {
                                    tx_state = MultiStmtTxState::Explicit;
                                    block.rollback = false;
                                    session.record_success(Some("BEGIN"), context.as_ref());
                                    write_message(socket, b'C', b"BEGIN\0")?;
                                }
                                MultiStmtTxState::Idle => {
                                    match context.execute_query("BEGIN", false, &cancel) {
                                        Ok(_) => {
                                            tx_state = MultiStmtTxState::Explicit;
                                            block.rollback = false;
                                            session.record_success(Some("BEGIN"), context.as_ref());
                                            for (tag, body) in session.take_parameter_statuses() {
                                                write_message(socket, tag, &body)?;
                                            }
                                            write_message(socket, b'C', b"BEGIN\0")?;
                                        }
                                        Err(error) => {
                                            session.record_error(context.as_ref());
                                            write_query_conn_error(
                                                socket,
                                                &error,
                                                text,
                                                prefix_chars,
                                            )?;
                                            failed = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        if matches!(command, "COMMIT" | "ROLLBACK") {
                            if tx_state == MultiStmtTxState::Idle {
                                if let Some(messages) =
                                    session.outside_end(command, context.as_ref())
                                {
                                    for (tag, body) in messages {
                                        write_message(socket, tag, &body)?;
                                    }
                                }
                                continue;
                            }
                            let failed_commit = session.failed_commit(command, context.as_ref());
                            let effective_cmd = if failed_commit { "ROLLBACK" } else { command };
                            match context.execute_query(effective_cmd, false, &cancel) {
                                Ok(_) => {
                                    tx_state = MultiStmtTxState::Idle;
                                    block.rollback = false;
                                    session.record_success(Some(effective_cmd), context.as_ref());
                                    for (tag, body) in session.take_parameter_statuses() {
                                        write_message(socket, tag, &body)?;
                                    }
                                    write_message(
                                        socket,
                                        b'C',
                                        format!("{effective_cmd}\0").as_bytes(),
                                    )?;
                                }
                                Err(error) => {
                                    session.record_error(context.as_ref());
                                    write_query_conn_error(socket, &error, text, prefix_chars)?;
                                    failed = true;
                                    break;
                                }
                            }
                            continue;
                        }

                        if !ensure_implicit(&mut tx_state, &mut block, session, socket)? {
                            failed = true;
                            break;
                        }
                        for (tag, body) in &temporal_diagnostics {
                            write_message(socket, *tag, body)?;
                        }
                        if let Err((state, message)) =
                            session.check_transaction_command(Some(command), context.as_ref())
                        {
                            session.record_error(context.as_ref());
                            write_error(socket, "ERROR", state, &message)?;
                            failed = true;
                            break;
                        }
                        let adapted = crate::pg_name::adapt(text, context.as_ref(), session)
                            .and_then(|adapted| {
                                crate::pg_sql::adapt_with_session(
                                    &adapted,
                                    context.as_ref(),
                                    session,
                                )
                            })
                            .and_then(|adapted| {
                                crate::pg_result::adapt_session_query(
                                    &adapted,
                                    self.startup_epoch_micros,
                                )
                                .map(|s| s.into_owned())
                            })
                            .and_then(|adapted| {
                                crate::pg_result::command(&adapted).map(|cmd| (adapted, cmd))
                            });
                        let (adapted_sql, exec_command) = match adapted {
                            Ok((adapted_sql, Some(exec_command))) => (adapted_sql, exec_command),
                            Ok((_, None)) => continue,
                            Err((state, message)) => {
                                session.record_error(context.as_ref());
                                write_session_adapt_error(
                                    socket,
                                    state,
                                    &message,
                                    text,
                                    prefix_chars,
                                    session,
                                )?;
                                failed = true;
                                break;
                            }
                        };
                        if exec_command == "INSERT" {
                            if let Err((state, message)) = crate::pg_extended::conflict_plan(
                                &adapted_sql,
                                context.as_ref(),
                                true,
                            ) {
                                session.record_error(context.as_ref());
                                write_error(socket, "ERROR", state, &message)?;
                                failed = true;
                                break;
                            }
                        }
                        let execution = match context.execute_query(&adapted_sql, false, &cancel) {
                            Ok(_) if cancel.is_cancelled() => Err(crate::conn::ConnError::Session(
                                "Query execution was interrupted".to_owned(),
                            )),
                            other => other,
                        };
                        match execution {
                            Ok(results) => {
                                session.record_success(Some(exec_command), context.as_ref());
                                for (tag, body) in session.take_parameter_statuses() {
                                    write_message(socket, tag, &body)?;
                                }
                                if results.len() != 1 {
                                    for result in &results {
                                        if let Some(lifecycle) = &result.response_lifecycle {
                                            lifecycle.finish();
                                        }
                                    }
                                    session.record_error(context.as_ref());
                                    write_error(
                                        socket,
                                        "ERROR",
                                        "0A000",
                                        "unsupported result multiplicity",
                                    )?;
                                    context.finish_protocol_response(Duration::ZERO);
                                    failed = true;
                                    break;
                                }
                                let style = match crate::pg_result::interval_style(
                                    &results[0],
                                    context.as_ref(),
                                ) {
                                    Ok(style) => style,
                                    Err(error) => {
                                        if let Some(lifecycle) = &results[0].response_lifecycle {
                                            lifecycle.finish();
                                        }
                                        session.record_error(context.as_ref());
                                        write_query_conn_error(
                                            socket,
                                            &error,
                                            text,
                                            prefix_chars,
                                        )?;
                                        context.finish_protocol_response(Duration::ZERO);
                                        failed = true;
                                        break;
                                    }
                                };
                                let started = std::time::Instant::now();
                                let response =
                                    crate::pg_result::write_result_with_cumulative_budget(
                                        socket,
                                        &results[0],
                                        exec_command,
                                        style,
                                        self.result_tracker.output_bounds_budget(),
                                        &mut cumulative_output_bytes,
                                        self.result_tracker.cumulative_output_budget(),
                                        Some(self.result_tracker.as_ref()),
                                    );
                                if let Some(lifecycle) = &results[0].response_lifecycle {
                                    lifecycle.add_write_duration(started.elapsed());
                                    lifecycle.finish();
                                }
                                if let Err(error) = response {
                                    if error.kind() == io::ErrorKind::InvalidData {
                                        session.record_error(context.as_ref());
                                        write_error(
                                            socket,
                                            "ERROR",
                                            crate::pg_result::encoding_sqlstate(&error),
                                            &error.to_string(),
                                        )?;
                                        context.finish_protocol_response(Duration::ZERO);
                                        failed = true;
                                        break;
                                    }
                                    socket.mark_framing_broken();
                                    return Err(error);
                                }
                                context.finish_protocol_response(Duration::ZERO);
                            }
                            Err(error) => {
                                session.record_error(context.as_ref());
                                write_query_conn_error(socket, &error, text, prefix_chars)?;
                                context.finish_protocol_response(Duration::ZERO);
                                failed = true;
                                break;
                            }
                        }
                    }
                }
            }

            if tx_state == MultiStmtTxState::Implicit {
                let cancelled_before_commit = !failed && cancel.is_cancelled();
                if failed || cancelled_before_commit {
                    // Clear active cancellation flags so the internal cleanup ROLLBACK
                    // itself is never rejected as interrupted.
                    context.finish_query_cancellation();
                }
                let end = if failed || cancelled_before_commit {
                    "ROLLBACK"
                } else {
                    "COMMIT"
                };
                match context.execute_query(end, false, &CancellationToken::new()) {
                    Ok(_) => {
                        block.rollback = false;
                        session.record_success(Some(end), context.as_ref());
                        for (tag, body) in session.take_parameter_statuses() {
                            write_message(socket, tag, &body)?;
                        }
                        if cancelled_before_commit {
                            session.record_error(context.as_ref());
                            write_error(
                                socket,
                                "ERROR",
                                "57014",
                                "canceling statement due to user request",
                            )?;
                        }
                    }
                    Err(error) => {
                        session.record_error(context.as_ref());
                        write_error(socket, "ERROR", sqlstate(&error), &error.to_string())?;
                        return Err(io::Error::other(
                            "could not finish PostgreSQL Query transaction",
                        ));
                    }
                }
            }
            drop(block);
            write_message(
                socket,
                b'Z',
                &[session.transaction_status(context.as_ref())],
            )?;
            Ok(CopyBlockOutcome::Handled)
        }) {
            Ok(res) => res,
            Err(QueryExecutionError::Io(err)) => Err(err),
            Err(QueryExecutionError::ActiveLimitExceeded) => {
                session.record_error(context.as_ref());
                write_error(
                    socket,
                    "ERROR",
                    "53300",
                    "too many active executing queries",
                )?;
                write_message(
                    socket,
                    b'Z',
                    &[session.transaction_status(context.as_ref())],
                )?;
                Ok(CopyBlockOutcome::Handled)
            }
        }
    }

    fn catalog_cancel(&self, pid: u32) -> Arc<CancellationToken> {
        self.active.lock().unwrap()[&pid].catalog_cancel.clone()
    }

    fn try_with_query<T>(
        &self,
        pid: u32,
        execute: impl FnOnce(&Arc<dyn TiDBContext>) -> T,
    ) -> Result<T, QueryExecutionError> {
        let (context, generation, query_slot) = {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = active
                .get_mut(&pid)
                .ok_or_else(|| QueryExecutionError::Io(invalid("unknown backend")))?;
            if entry.executing {
                return Err(QueryExecutionError::Io(invalid(
                    "backend already has an active command",
                )));
            }
            let Some(query_slot) = self.admission_tracker.try_enter_query() else {
                return Err(QueryExecutionError::ActiveLimitExceeded);
            };
            entry.catalog_cancel = Arc::new(CancellationToken::new());
            entry.generation = entry.generation.saturating_add(1);
            entry.executing = true;
            if self.stopped.load(Ordering::Acquire) {
                entry.catalog_cancel.cancel();
                entry.context.cancel();
            }
            (entry.context.clone(), entry.generation, query_slot)
        };
        let _ = generation;
        struct Completion<'a> {
            service: &'a PgService,
            pid: u32,
            _query_slot: ActiveQueryExecutionGuard,
        }
        impl Drop for Completion<'_> {
            fn drop(&mut self) {
                if let Some(entry) = self
                    .service
                    .active
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(&self.pid)
                {
                    entry.executing = false;
                    entry.context.finish_query_cancellation();
                }
            }
        }
        let completion = Completion {
            service: self,
            pid,
            _query_slot: query_slot,
        };
        #[cfg(test)]
        {
            let barrier = self
                .query_enter_barriers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&pid);
            if let Some((entered_tx, release_rx)) = barrier {
                let _ = entered_tx.send(generation);
                loop {
                    if self.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    match release_rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    }
                }
            }
        }
        let result = execute(&context);
        drop(completion);
        #[cfg(test)]
        maybe_pause_after_query_barrier(pid, generation, &self.stopped);
        Ok(result)
    }

    /// Runs a command under the same registry lock used by cancellation, so
    /// stale/idle CancelRequests cannot be carried into the next command.
    pub(crate) fn with_query<T>(
        &self,
        pid: u32,
        execute: impl FnOnce(&Arc<dyn TiDBContext>) -> T,
    ) -> io::Result<T> {
        self.try_with_query(pid, execute).map_err(|err| match err {
            QueryExecutionError::ActiveLimitExceeded => {
                invalid("too many active executing queries")
            }
            QueryExecutionError::Io(io_err) => io_err,
        })
    }
}

#[derive(Debug)]
enum QueryExecutionError {
    ActiveLimitExceeded,
    Io(io::Error),
}

struct PgAliveProbeGuard<'a> {
    context: &'a dyn TiDBContext,
    installed: bool,
}

impl<'a> PgAliveProbeGuard<'a> {
    fn install(context: &'a dyn TiDBContext, socket: &PgTransport, enabled: bool) -> Self {
        if enabled && let Some(probe) = socket.connection_alive_probe() {
            context.set_connection_alive_probe(Some(probe));
            return Self {
                context,
                installed: true,
            };
        }
        Self {
            context,
            installed: false,
        }
    }
}

impl Drop for PgAliveProbeGuard<'_> {
    fn drop(&mut self) {
        if self.installed {
            self.context.set_connection_alive_probe(None);
        }
    }
}
fn verifier_within_auth_budget(
    verifier: &astersql_privilege_privileges::PgScramVerifier,
    budget: &PgFrozenAuthBudgetSpec,
) -> bool {
    (budget.min_scram_iterations..=budget.max_scram_iterations).contains(&verifier.iterations)
        && (1..=budget.max_scram_salt_bytes).contains(&verifier.salt.len())
}

pub(crate) fn scram_exchange(
    socket: &mut (impl Read + Write),
    context: &dyn TiDBContext,
    user: &str,
    peer_host: &str,
) -> io::Result<Option<(String, VerifiedScramIdentity)>> {
    scram_exchange_with_budget(
        socket,
        context,
        user,
        peer_host,
        PG_FROZEN_AUTH_BUDGET_SPEC,
        None,
    )
}

pub(crate) fn scram_exchange_with_budget(
    socket: &mut (impl Read + Write),
    context: &dyn TiDBContext,
    user: &str,
    peer_host: &str,
    budget: PgFrozenAuthBudgetSpec,
    tracker: Option<&Arc<PgAuthExchangeTracker>>,
) -> io::Result<Option<(String, VerifiedScramIdentity)>> {
    fn failure(socket: &mut impl Write) -> io::Result<Option<(String, VerifiedScramIdentity)>> {
        write_error(socket, "FATAL", "28P01", AUTHENTICATION_FAILURE)?;
        Ok(None)
    }
    let _exchange_guard = tracker.map(PgAuthExchangeTracker::begin_exchange);
    let outcome = (|| {
        let mut mechanisms = MECHANISM.as_bytes().to_vec();
        mechanisms.extend_from_slice(b"\0\0");
        write_authentication(socket, 10, &mechanisms)?;

        // Both frontend SCRAM frames are bounded by the per-frame ceiling,
        // the shared cumulative exchange byte budget, and the round limit.
        let mut remaining = budget.max_auth_cumulative_wire_bytes;
        let mut cumulative_wire_bytes = 0usize;
        let mut rounds = 0usize;
        if rounds >= budget.max_auth_rounds {
            if let Some(tracker) = tracker {
                tracker.record_frame_budget_rejection();
            }
            return Err(invalid("SASL exchange round budget exceeded"));
        }
        let initial = match read_sasl_response(
            socket,
            &mut remaining,
            budget.max_auth_frame_wire_bytes,
        ) {
            Ok(body) => body,
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidData
                    && error.to_string() == "SASL exchange byte budget exceeded"
                    && let Some(tracker) = tracker
                {
                    tracker.record_frame_budget_rejection();
                }
                return Err(error);
            }
        };
        let initial_wire_bytes = initial.len().saturating_add(5);
        cumulative_wire_bytes = cumulative_wire_bytes.saturating_add(initial_wire_bytes);
        rounds += 1;
        if let Some(tracker) = tracker {
            tracker.record_frame(initial_wire_bytes, cumulative_wire_bytes, rounds);
        }
        let first = ClientFirst::parse_initial(&initial)
            .ok_or_else(|| invalid("invalid SASL initial response"))?;
        let mut suffix = [0; 18];
        rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(&mut suffix)
            .map_err(|_| invalid("secure random unavailable"))?;
        let pending = match context.pg_scram_credentials(user, peer_host) {
            Ok(credentials) => {
                if verifier_within_auth_budget(&credentials.verifier, &budget) {
                    if let Some(tracker) = tracker {
                        tracker.record_scram_iterations(credentials.verifier.iterations);
                    }
                    first.challenge(credentials, &suffix)
                } else {
                    if let Some(tracker) = tracker {
                        tracker.record_kdf_budget_rejection();
                    }
                    first
                        .challenge_unavailable(user, &suffix)
                        .map_err(|_| invalid("secure random unavailable"))?
                }
            }
            Err(_) => first
                .challenge_unavailable(user, &suffix)
                .map_err(|_| invalid("secure random unavailable"))?,
        };
        write_authentication(socket, 11, pending.server_first().as_bytes())?;

        if rounds >= budget.max_auth_rounds {
            if let Some(tracker) = tracker {
                tracker.record_frame_budget_rejection();
            }
            return Err(invalid("SASL exchange round budget exceeded"));
        }
        let response = match read_sasl_response(
            socket,
            &mut remaining,
            budget.max_auth_frame_wire_bytes,
        ) {
            Ok(body) => body,
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidData
                    && error.to_string() == "SASL exchange byte budget exceeded"
                    && let Some(tracker) = tracker
                {
                    tracker.record_frame_budget_rejection();
                }
                return Err(error);
            }
        };
        let response_wire_bytes = response.len().saturating_add(5);
        cumulative_wire_bytes = cumulative_wire_bytes.saturating_add(response_wire_bytes);
        rounds += 1;
        if let Some(tracker) = tracker {
            tracker.record_frame(response_wire_bytes, cumulative_wire_bytes, rounds);
        }
        match pending.verify_final(&response) {
            Ok(verified) => {
                if let Some(tracker) = tracker {
                    tracker.record_succeeded();
                }
                Ok(Some(verified))
            }
            Err(FinalError::Invalid) => Err(invalid("invalid SCRAM final response")),
            Err(FinalError::InvalidPassword) => failure(socket),
        }
    })();
    if let Err(error) = &outcome
        && matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
        && let Some(tracker) = tracker
    {
        tracker.record_deadline_rejection();
    }
    outcome
}

fn read_sasl_response(
    socket: &mut impl Read,
    remaining: &mut usize,
    max_frame_wire_bytes: usize,
) -> io::Result<Vec<u8>> {
    let limit = (*remaining).min(max_frame_wire_bytes);
    let (_, body) =
        read_message_with_wire_limit(socket, FrontendPhase::Sasl, limit, |size| vec![0; size])?;
    *remaining -= body.len() + 5;
    Ok(body)
}

fn write_authentication(socket: &mut impl Write, code: u32, data: &[u8]) -> io::Result<()> {
    let mut body = code.to_be_bytes().to_vec();
    body.extend_from_slice(data);
    write_message(socket, b'R', &body)
}

// Only in-module, static diagnostics may cross the wire as protocol errors.
#[derive(Debug)]
struct PgProtocolError(&'static str);

impl std::fmt::Display for PgProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PgProtocolError {}

pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, PgProtocolError(message))
}
fn read_initial(socket: &mut PgTransport) -> io::Result<Vec<u8>> {
    read_initial_with_buffer(socket, |size| vec![0; size])
}

/// Read one initial PostgreSQL negotiation/startup/cancel packet while enforcing
/// every frame-kind length bound strictly before invoking `allocate_packet`.
pub(crate) fn read_initial_with_buffer(
    socket: &mut impl Read,
    allocate_packet: impl FnOnce(usize) -> Vec<u8>,
) -> io::Result<Vec<u8>> {
    let mut header = [0; 8];
    socket.read_exact(&mut header[..4])?;
    let Ok(len) = usize::try_from(u32::from_be_bytes(header[..4].try_into().unwrap())) else {
        return Err(invalid("invalid startup length"));
    };
    if !(header.len()..=MAX_STARTUP_LENGTH).contains(&len) {
        return Err(invalid("invalid startup length"));
    }
    socket.read_exact(&mut header[4..])?;
    let code = u32::from_be_bytes(header[4..].try_into().unwrap());
    if matches!(code, SSL_REQUEST | GSS_REQUEST) {
        if len != header.len() {
            return Err(invalid("invalid encryption request length"));
        }
    } else if code == CANCEL_REQUEST {
        if !(MIN_CANCEL_REQUEST_LEN..=MAX_CANCEL_REQUEST_LEN).contains(&len) {
            return Err(invalid("invalid cancel key length"));
        }
    } else if len < MIN_STARTUP_LENGTH {
        return Err(invalid("invalid startup length"));
    }
    let mut packet = allocate_packet(len);
    debug_assert_eq!(packet.len(), len);
    packet[..header.len()].copy_from_slice(&header);
    socket.read_exact(&mut packet[header.len()..])?;
    Ok(packet)
}
pub(crate) fn read_message(
    socket: &mut impl Read,
    phase: FrontendPhase,
) -> io::Result<(u8, Vec<u8>)> {
    read_message_with_buffer(socket, phase, |size| vec![0; size])
}

pub(crate) fn read_message_with_buffer(
    socket: &mut impl Read,
    phase: FrontendPhase,
    allocate_body: impl FnOnce(usize) -> Vec<u8>,
) -> io::Result<(u8, Vec<u8>)> {
    read_message_with_wire_limit(socket, phase, usize::MAX, allocate_body)
}

pub(crate) fn read_message_with_wire_limit(
    socket: &mut impl Read,
    phase: FrontendPhase,
    max_wire_bytes: usize,
    allocate_body: impl FnOnce(usize) -> Vec<u8>,
) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    let budget_error = || invalid("SASL exchange byte budget exceeded");
    let max_body = max_wire_bytes
        .checked_sub(header.len())
        .ok_or_else(budget_error)?;
    socket.read_exact(&mut header)?;
    let Ok(len) = usize::try_from(u32::from_be_bytes(header[1..].try_into().unwrap())) else {
        return Err(invalid("invalid message length"));
    };
    if !(4..=MAX_MESSAGE).contains(&len) {
        return Err(invalid("invalid message length"));
    }
    let body_len = len - 4;
    if body_len > max_body {
        return Err(budget_error());
    }
    let tag = header[0];
    match (phase, tag) {
        (FrontendPhase::Sasl, b'p') => {}
        (FrontendPhase::Sasl, _) => {
            return Err(invalid("expected SASL response during authentication"));
        }
        (FrontendPhase::Ready, b'p') => {
            return Err(invalid("unexpected authentication response after startup"));
        }
        (FrontendPhase::Ready, b'X') if body_len != 0 => {
            return Err(invalid("Terminate must be empty"));
        }
        (FrontendPhase::Ready, _) => {}
    }
    let mut body = allocate_body(body_len);
    debug_assert_eq!(body.len(), body_len);
    socket.read_exact(&mut body)?;
    Ok((tag, body))
}

/// Pre-allocation admission decision for a frontend wire frame whose outer
/// length already satisfied `4..=MAX_MESSAGE`.
pub(crate) enum FrameAdmission {
    /// Allocate and read `body_len` bytes normally.
    Accept,
    /// Reject without heap-allocating `body_len` bytes; drain the bounded wire
    /// payload through a fixed stack scratch buffer so the stream stays aligned
    /// at the next message boundary, then return `FrameRejected`.
    RejectAndDrain,
    /// Reject immediately without reading or allocating the body, closing the
    /// connection with `FATAL 08P01`.
    RejectAndClose(&'static str),
}

/// Outcome of reading a frontend wire frame while polling for active command
/// cancellation and input deadlines (used by COPY IN while waiting for
/// `CopyData`/`CopyDone`).
pub(crate) enum CancellableWireMessage {
    Message(u8, Vec<u8>),
    /// Frame had a valid outer wire length (`4..=MAX_MESSAGE`), failed
    /// pre-allocation budget admission, and its payload was drained cleanly
    /// without heap allocation so the connection remains synchronized.
    FrameRejected,
    Cancelled,
    /// Per-message idle timeout expired at a clean frame boundary (`header_read == 0`).
    IdleTimeout,
    /// Total COPY IN input deadline expired at a clean frame boundary (`header_read == 0`).
    TotalDeadlineExceeded,
    Shutdown,
    Eof,
}

/// Read a single PostgreSQL frontend message while waking promptly when
/// `cancel` is triggered at a clean message boundary (`header_read == 0`) or
/// immediately when `shutdown` is requested (even mid-frame).
/// Expects the caller to configure a short socket read timeout slice on
/// `socket` and restore it afterwards; enforces both `idle_budget` and
/// `total_deadline` across slices and invokes `admit_frame` before allocating
/// the message body buffer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_message_cancellable(
    socket: &mut PgTransport,
    phase: FrontendPhase,
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    idle_budget: Option<Duration>,
    total_deadline: Option<Instant>,
    mut on_wait_poll: impl FnMut(),
    mut admit_frame: impl FnMut(u8, usize) -> FrameAdmission,
) -> io::Result<CancellableWireMessage> {
    let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
    let started = Instant::now();
    let mut cancel_seen_at: Option<Instant> = None;
    let mut header = [0u8; 5];
    let mut header_read = 0usize;
    while header_read < header.len() {
        if is_shutdown() {
            return Ok(CancellableWireMessage::Shutdown);
        }
        if header_read == 0 {
            if cancel.is_cancelled() {
                return Ok(CancellableWireMessage::Cancelled);
            }
            if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(CancellableWireMessage::TotalDeadlineExceeded);
            }
            if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                return Ok(CancellableWireMessage::IdleTimeout);
            }
        } else {
            if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "COPY IN total input deadline exceeded mid-frame",
                ));
            }
            if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for COPY message",
                ));
            }
        }
        match socket.read(&mut header[header_read..]) {
            Ok(0) => return Ok(CancellableWireMessage::Eof),
            Ok(n) => {
                header_read += n;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if is_shutdown() {
                    return Ok(CancellableWireMessage::Shutdown);
                }
                if header_read == 0 {
                    if cancel.is_cancelled() {
                        return Ok(CancellableWireMessage::Cancelled);
                    }
                    on_wait_poll();
                    if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Ok(CancellableWireMessage::TotalDeadlineExceeded);
                    }
                    if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                        return Ok(CancellableWireMessage::IdleTimeout);
                    }
                } else {
                    if cancel.is_cancelled() {
                        let since = cancel_seen_at.get_or_insert_with(Instant::now);
                        if since.elapsed() >= PG_IO_TIMEOUT {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "timed out reading COPY frame after cancellation",
                            ));
                        }
                    }
                    if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "COPY IN total input deadline exceeded mid-frame",
                        ));
                    }
                    if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for COPY message",
                        ));
                    }
                }
                continue;
            }
            Err(error) => {
                if is_shutdown() {
                    return Ok(CancellableWireMessage::Shutdown);
                }
                return Err(error);
            }
        }
    }
    if is_shutdown() {
        return Ok(CancellableWireMessage::Shutdown);
    }
    let tag = header[0];
    let Ok(len) = usize::try_from(u32::from_be_bytes(header[1..].try_into().unwrap())) else {
        return Err(invalid("invalid message length"));
    };
    if !(4..=MAX_MESSAGE).contains(&len) {
        return Err(invalid("invalid message length"));
    }
    match (phase, tag) {
        (FrontendPhase::Sasl, b'p') => {}
        (FrontendPhase::Sasl, _) => {
            return Err(invalid("expected SASL response during authentication"));
        }
        (FrontendPhase::Ready, b'p') => {
            return Err(invalid("unexpected authentication response after startup"));
        }
        (FrontendPhase::Ready, _) => {}
    }
    let body_len = len - 4;
    match admit_frame(tag, body_len) {
        FrameAdmission::RejectAndClose(message) => return Err(invalid(message)),
        FrameAdmission::RejectAndDrain => {
            let mut scratch = [0u8; 4096];
            let mut remaining = body_len;
            while remaining > 0 {
                if is_shutdown() {
                    return Ok(CancellableWireMessage::Shutdown);
                }
                if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "COPY IN total input deadline exceeded mid-frame",
                    ));
                }
                if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out reading COPY message body",
                    ));
                }
                let take = remaining.min(scratch.len());
                match socket.read(&mut scratch[..take]) {
                    Ok(0) => return Ok(CancellableWireMessage::Eof),
                    Ok(n) => {
                        remaining -= n;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        if is_shutdown() {
                            return Ok(CancellableWireMessage::Shutdown);
                        }
                        if cancel.is_cancelled() {
                            let since = cancel_seen_at.get_or_insert_with(Instant::now);
                            if since.elapsed() >= PG_IO_TIMEOUT {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "timed out draining rejected COPY body after cancellation",
                                ));
                            }
                        }
                        if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "COPY IN total input deadline exceeded mid-frame",
                            ));
                        }
                        if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "timed out reading COPY message body",
                            ));
                        }
                        continue;
                    }
                    Err(error) => {
                        if is_shutdown() {
                            return Ok(CancellableWireMessage::Shutdown);
                        }
                        return Err(error);
                    }
                }
            }
            return Ok(CancellableWireMessage::FrameRejected);
        }
        FrameAdmission::Accept => {}
    }
    let mut body = vec![0u8; body_len];
    let mut body_read = 0usize;
    while body_read < body_len {
        if is_shutdown() {
            return Ok(CancellableWireMessage::Shutdown);
        }
        if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "COPY IN total input deadline exceeded mid-frame",
            ));
        }
        if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out reading COPY message body",
            ));
        }
        match socket.read(&mut body[body_read..]) {
            Ok(0) => return Ok(CancellableWireMessage::Eof),
            Ok(n) => {
                body_read += n;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if is_shutdown() {
                    return Ok(CancellableWireMessage::Shutdown);
                }
                if cancel.is_cancelled() {
                    let since = cancel_seen_at.get_or_insert_with(Instant::now);
                    if since.elapsed() >= PG_IO_TIMEOUT {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out reading COPY body after cancellation",
                        ));
                    }
                }
                if total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "COPY IN total input deadline exceeded mid-frame",
                    ));
                }
                if idle_budget.is_some_and(|budget| started.elapsed() >= budget) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out reading COPY message body",
                    ));
                }
                continue;
            }
            Err(error) => {
                if is_shutdown() {
                    return Ok(CancellableWireMessage::Shutdown);
                }
                return Err(error);
            }
        }
    }
    Ok(CancellableWireMessage::Message(tag, body))
}

/// Outcome of writing a single PostgreSQL backend wire frame while polling
/// for active command cancellation or server shutdown (used by COPY OUT streaming).
pub(crate) enum CancellableWriteOutcome {
    /// Complete frame was written and flushed cleanly.
    Written,
    /// Cancellation was observed at a clean frame boundary (zero bytes of this
    /// frame were written to the socket); the connection remains properly
    /// framed and may send `ErrorResponse`.
    CancelledClean,
    /// Cancellation was observed after writing a partial prefix of this frame
    /// (or while flushing TLS records); framing is broken and the caller must
    /// close the connection without writing `ErrorResponse`, `FATAL`,
    /// `CopyDone`, or `CommandComplete`.
    CancelledPartial,
    /// Server shutdown (`PgService::close()`) was observed before or during
    /// writing this frame; framing is marked broken and the caller must close
    /// immediately without appending `ErrorResponse`, `FATAL`, `CopyDone`,
    /// `CommandComplete`, or `ReadyForQuery`.
    Shutdown,
}

/// Write a single PostgreSQL backend message while waking promptly when
/// `cancel` or `shutdown` is triggered during a blocked send. Expects the
/// caller to configure a short socket write timeout slice on `socket` and
/// restore it afterwards; enforces `write_budget` across slices.
pub(crate) fn write_message_cancellable(
    socket: &mut PgTransport,
    tag: u8,
    body: &[u8],
    cancel: &CancellationToken,
    shutdown: Option<&AtomicBool>,
    write_budget: Option<Duration>,
    mut on_write_blocked: impl FnMut(usize),
) -> io::Result<CancellableWriteOutcome> {
    let is_shutdown = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
    if is_shutdown() || !socket.is_peer_alive() {
        socket.mark_framing_broken();
        return Ok(CancellableWriteOutcome::Shutdown);
    }
    if cancel.is_cancelled() {
        return Ok(CancellableWriteOutcome::CancelledClean);
    }
    let len = u32::try_from(body.len().checked_add(4).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "PostgreSQL frame length overflow",
        )
    })?)
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "PostgreSQL frame length overflow",
        )
    })?;
    let mut frame = Vec::with_capacity(5 + body.len());
    frame.push(tag);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(body);

    let started = Instant::now();
    let is_tls = socket.tls_state().is_some();
    let mut written = 0usize;
    let mut write_attempted = false;

    while written < frame.len() {
        if is_shutdown() || !socket.is_peer_alive() {
            socket.mark_framing_broken();
            return Ok(CancellableWriteOutcome::Shutdown);
        }
        if cancel.is_cancelled() {
            if written == 0 && (!is_tls || !write_attempted) {
                return Ok(CancellableWriteOutcome::CancelledClean);
            }
            socket.mark_framing_broken();
            return Ok(CancellableWriteOutcome::CancelledPartial);
        }
        #[cfg(test)]
        crate::pg_copy::maybe_inject_copy_out_write_fault(socket, tag, &frame, &mut written)?;
        #[cfg(test)]
        if let Some(outcome) = crate::pg_copy::maybe_block_copy_out_write(
            socket,
            tag,
            &frame,
            &mut written,
            cancel,
            shutdown,
            write_budget,
            started,
        )? {
            return Ok(outcome);
        }
        write_attempted = true;
        match socket.write(&frame[written..]) {
            Ok(0) => {
                socket.mark_framing_broken();
                if is_shutdown() {
                    return Ok(CancellableWriteOutcome::Shutdown);
                }
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write PostgreSQL COPY OUT frame",
                ));
            }
            Ok(n) => {
                written += n;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if is_shutdown() || !socket.is_peer_alive() {
                    socket.mark_framing_broken();
                    return Ok(CancellableWriteOutcome::Shutdown);
                }
                if cancel.is_cancelled() {
                    if written == 0 && !is_tls {
                        return Ok(CancellableWriteOutcome::CancelledClean);
                    }
                    socket.mark_framing_broken();
                    return Ok(CancellableWriteOutcome::CancelledPartial);
                }
                on_write_blocked(written);
                if let Some(budget) = write_budget
                    && started.elapsed() >= budget
                {
                    socket.mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out writing PostgreSQL COPY OUT frame",
                    ));
                }
                continue;
            }
            Err(error) => {
                socket.mark_framing_broken();
                if is_shutdown() {
                    return Ok(CancellableWriteOutcome::Shutdown);
                }
                return Err(error);
            }
        }
    }

    loop {
        if is_shutdown() || !socket.is_peer_alive() {
            socket.mark_framing_broken();
            return Ok(CancellableWriteOutcome::Shutdown);
        }
        match socket.flush() {
            Ok(()) => return Ok(CancellableWriteOutcome::Written),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if is_shutdown() || !socket.is_peer_alive() {
                    socket.mark_framing_broken();
                    return Ok(CancellableWriteOutcome::Shutdown);
                }
                if cancel.is_cancelled() {
                    socket.mark_framing_broken();
                    return Ok(CancellableWriteOutcome::CancelledPartial);
                }
                on_write_blocked(written);
                if let Some(budget) = write_budget
                    && started.elapsed() >= budget
                {
                    socket.mark_framing_broken();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out flushing PostgreSQL COPY OUT frame",
                    ));
                }
                continue;
            }
            Err(error) => {
                socket.mark_framing_broken();
                if is_shutdown() {
                    return Ok(CancellableWriteOutcome::Shutdown);
                }
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum PgOutputWriteFaultMode {
    /// Fail immediately before writing any bytes of `header + body` (0 bytes
    /// written), used to inject pre-first-frame and clean inter-frame write
    /// failures without mocking SQL execution or results.
    FailBeforeFrame { kind: io::ErrorKind },
    /// Flush an incomplete prefix of `header + body` (`1..total_len - 1`) to
    /// the wire and return an `io::Error` with `kind`, proving half-frame
    /// close without appending `ErrorResponse`, `FATAL`, `C`, or `Z`.
    FailAfterPartialPrefix {
        prefix_bytes: usize,
        kind: io::ErrorKind,
    },
}

#[cfg(test)]
struct PgOutputWriteFaultState {
    target_tag: u8,
    skip_matching_frames: u64,
    mode: PgOutputWriteFaultMode,
}

#[cfg(test)]
static PG_OUTPUT_WRITE_FAULT: Mutex<Option<PgOutputWriteFaultState>> = Mutex::new(None);

#[cfg(test)]
pub(crate) struct PgOutputWriteFaultGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for PgOutputWriteFaultGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = PG_OUTPUT_WRITE_FAULT.lock() {
            *slot = None;
        }
    }
}

/// Install a deterministic one-shot backend frame write fault on the matching
/// PostgreSQL message tag without mocking SQL execution, results, or
/// transactions.
#[cfg(test)]
pub(crate) fn install_output_write_fault(
    target_tag: u8,
    skip_matching_frames: u64,
    mode: PgOutputWriteFaultMode,
) -> PgOutputWriteFaultGuard {
    let mut slot = PG_OUTPUT_WRITE_FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(PgOutputWriteFaultState {
        target_tag,
        skip_matching_frames,
        mode,
    });
    PgOutputWriteFaultGuard { _private: () }
}

#[cfg(test)]
pub(crate) fn maybe_inject_output_write_fault(
    socket: &mut impl Write,
    tag: u8,
    header: &[u8; 5],
    body: &[u8],
) -> io::Result<()> {
    let mode = {
        let mut slot = PG_OUTPUT_WRITE_FAULT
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
    match mode {
        PgOutputWriteFaultMode::FailBeforeFrame { kind } => Err(io::Error::new(
            kind,
            "injected PostgreSQL output pre-frame write failure",
        )),
        PgOutputWriteFaultMode::FailAfterPartialPrefix { prefix_bytes, kind } => {
            let total_len = header.len().saturating_add(body.len());
            let prefix = prefix_bytes.clamp(1, total_len.saturating_sub(1).max(1));
            let header_part = prefix.min(header.len());
            socket.write_all(&header[..header_part])?;
            if prefix > header.len() {
                socket.write_all(&body[..(prefix - header.len())])?;
            }
            let _ = socket.flush();
            Err(io::Error::new(
                kind,
                "injected PostgreSQL output half-frame write failure",
            ))
        }
    }
}

#[cfg(all(test, unix))]
fn set_tcp_socket_sndbuf_for_test(stream: &std::net::TcpStream, bytes: usize) {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd;

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    const SOL_SOCKET: c_int = 0xffff;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    const SO_SNDBUF: c_int = 0x1001;
    #[cfg(target_os = "linux")]
    const SOL_SOCKET: c_int = 1;
    #[cfg(target_os = "linux")]
    const SO_SNDBUF: c_int = 7;

    unsafe extern "C" {
        fn setsockopt(
            socket: c_int,
            level: c_int,
            name: c_int,
            value: *const c_void,
            option_len: u32,
        ) -> c_int;
    }

    let size = c_int::try_from(bytes).unwrap_or(c_int::MAX);
    let _ = unsafe {
        setsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_SNDBUF,
            (&size as *const c_int).cast::<c_void>(),
            std::mem::size_of::<c_int>() as u32,
        )
    };
}

#[cfg(all(test, not(unix)))]
fn set_tcp_socket_sndbuf_for_test(_stream: &std::net::TcpStream, _bytes: usize) {}

pub(crate) fn write_message(socket: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    write_message_with_max_frame_bytes(
        socket,
        tag,
        body,
        crate::pg_result::PG_FROZEN_OUTPUT_BUDGET_SPEC.max_output_frame_bytes,
    )
}

pub(crate) fn write_message_with_max_frame_bytes(
    socket: &mut impl Write,
    tag: u8,
    body: &[u8],
    max_output_frame_bytes: usize,
) -> io::Result<()> {
    let wire_len =
        crate::pg_result::checked_output_frame_wire_length(body.len(), max_output_frame_bytes)?;
    let mut header = [tag; 5];
    header[1..].copy_from_slice(&wire_len.to_be_bytes());
    #[cfg(test)]
    maybe_inject_output_write_fault(socket, tag, &header, body)?;
    socket.write_all(&header)?;
    socket.write_all(body)?;
    socket.flush()
}
pub(crate) fn write_error(
    socket: &mut impl Write,
    severity: &str,
    state: &str,
    message: &str,
) -> io::Result<()> {
    write_error_position(socket, severity, state, message, None)
}

pub(crate) fn write_connection_failure(
    socket: &mut impl Write,
    error: &io::Error,
) -> io::Result<()> {
    let message = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<PgProtocolError>())
        .map_or("PostgreSQL connection failed", |error| error.0);
    write_error(socket, "FATAL", "08P01", message)
}

/// Relation resolution supplies its original character cursor; syntax errors
/// otherwise use the formal parser's quote/EOF cursor. Never locate errors in
/// adapted SQL or infer a position from an engine message.
pub(crate) fn write_sql_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    original_sql: &str,
    relation_position: Option<usize>,
) -> io::Result<()> {
    let position = if relation_position.is_some() {
        relation_position
    } else if matches!(state, "42P18" | "42P02") {
        struct Location {
            offset: Option<usize>,
            parameter: bool,
        }
        impl astersql_parser_ast::Visitor for Location {
            fn enter(&mut self, node: &dyn astersql_parser_ast::Node) -> bool {
                if let Some(expr) = node
                    .as_any()
                    .downcast_ref::<astersql_parser_ast::ExprNode>()
                {
                    let matches = if self.parameter {
                        matches!(expr.Kind, astersql_parser_ast::ExprKind::ParamMarker { .. })
                    } else {
                        matches!(&expr.Kind, astersql_parser_ast::ExprKind::Array { Elements, .. } if Elements.is_empty())
                    };
                    if matches && self.offset.is_none() {
                        self.offset = Some(expr.OriginTextPosition as usize);
                    }
                }
                false
            }
            fn leave(&mut self, _: &dyn astersql_parser_ast::Node) -> bool {
                true
            }
        }
        let mut location = Location {
            offset: None,
            parameter: state == "42P02",
        };
        if let Ok((statements, _)) =
            astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL)
                .ParseSQL(original_sql, &[])
        {
            for statement in statements {
                statement.accept(&mut location);
            }
        }
        location
            .offset
            .and_then(|offset| original_sql.get(..offset))
            .map(|prefix| prefix.chars().count() + 1)
    } else if state == "42601" {
        let mut parser =
            astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL);
        if parser.ParseSQL(original_sql, &[]).is_err() {
            parser.PostgreSQLSyntaxErrorPosition()
        } else {
            None
        }
    } else if state == "0A000"
        && message == "PostgreSQL DELETE USING is unsupported by the shared executor"
    {
        let mut parser =
            astersql_parser::Parser::with_dialect(astersql_parser_ast::SqlDialect::PostgreSQL);
        parser
            .ParseSQL(original_sql, &[])
            .ok()
            .and_then(|(statements, _)| {
                statements.first().and_then(|statement| {
                    statement
                        .as_any()
                        .downcast_ref::<astersql_parser_ast::DeleteStmt>()
                        .and_then(|delete| delete.UsingOffset.map(|offset| offset + 1))
                })
            })
    } else {
        None
    };
    write_error_position(socket, "ERROR", state, message, position)
}

pub(crate) fn write_error_position(
    socket: &mut impl Write,
    severity: &str,
    state: &str,
    message: &str,
    position: Option<usize>,
) -> io::Result<()> {
    write_function_error_with_severity(socket, severity, state, message, position, None, None)
}

pub(crate) fn write_function_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    position: Option<usize>,
    hint: Option<&str>,
) -> io::Result<()> {
    write_function_error_with_severity(socket, "ERROR", state, message, position, hint, None)
}
/// Interval template hints come from a typed engine diagnostic.
pub(crate) fn temporal_error_hint(error: &crate::conn::ConnError) -> Option<&'static str> {
    match error {
        crate::conn::ConnError::PgTemporal(
            astersql_types::pg_temporal::PgTemporalError::IntervalFormat,
        ) => Some("Intervals are not tied to specific calendar dates."),
        _ => None,
    }
}

/// Detail comes from a typed engine diagnostic, never from SQL text or message matching.
pub(crate) fn temporal_error_detail(error: &crate::conn::ConnError) -> Option<&'static str> {
    match error {
        crate::conn::ConnError::PgTemporal(
            astersql_types::pg_temporal::PgTemporalError::IntervalWeek,
        ) => Some("Months usually have fractional weeks."),
        _ => None,
    }
}

pub(crate) fn write_error_detail(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    detail: &str,
) -> io::Result<()> {
    write_function_error_with_severity(socket, "ERROR", state, message, None, None, Some(detail))
}

fn write_query_conn_error(
    socket: &mut PgTransport,
    error: &crate::conn::ConnError,
    statement_sql: &str,
    prefix_chars: usize,
) -> io::Result<()> {
    if let Some(hint) = temporal_error_hint(error) {
        write_function_error(socket, sqlstate(error), &error.to_string(), None, Some(hint))
    } else if let Some(detail) = temporal_error_detail(error) {
        write_error_detail(socket, sqlstate(error), &error.to_string(), detail)
    } else if let crate::conn::ConnError::PgFunction(function) = error {
        let position = function.position.and_then(|offset| {
            statement_sql
                .get(..offset)
                .map(|prefix| prefix_chars + prefix.chars().count() + 1)
        });
        write_function_error_with_severity(
            socket,
            "ERROR",
            function.state,
            &function.message,
            position,
            function.hint,
            function.detail,
        )
    } else if let crate::conn::ConnError::PgArray(array) = error {
        let position = array.position.and_then(|offset| {
            statement_sql
                .get(..offset)
                .map(|prefix| prefix_chars + prefix.chars().count() + 1)
        });
        write_sql_error(
            socket,
            array.state,
            &error.to_string(),
            statement_sql,
            position,
        )
    } else {
        write_error(socket, "ERROR", sqlstate(error), &error.to_string())
    }
}

fn write_session_adapt_error(
    socket: &mut PgTransport,
    state: &str,
    message: &str,
    statement_sql: &str,
    prefix_chars: usize,
    session: &crate::pg_session::PgSession,
) -> io::Result<()> {
    let position = session
        .relation_error_position
        .map(|pos| prefix_chars + pos);
    if let Some(detail) = session.error_detail {
        write_function_error_with_severity(
            socket,
            "ERROR",
            state,
            message,
            position,
            session.function_error_hint,
            Some(detail),
        )
    } else if let Some(hint) = session.function_error_hint {
        write_function_error(socket, state, message, position, Some(hint))
    } else {
        write_sql_error(socket, state, message, statement_sql, position)
    }
}

pub(crate) fn write_function_error_with_severity(
    socket: &mut impl Write,
    severity: &str,
    state: &str,
    message: &str,
    position: Option<usize>,
    hint: Option<&str>,
    detail: Option<&str>,
) -> io::Result<()> {
    let mut body = Vec::new();
    for (tag, text) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', state),
        (b'M', message),
    ] {
        body.push(tag);
        body.extend(text.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    if let Some(detail) = detail {
        body.push(b'D');
        body.extend(detail.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    if let Some(hint) = hint {
        body.push(b'H');
        body.extend(hint.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    if let Some(position) = position {
        body.push(b'P');
        body.extend_from_slice(position.to_string().as_bytes());
        body.push(0);
    }
    body.push(0);
    write_message(socket, b'E', &body)
}

/// Map known canonical engine errors at the PG boundary. Unknown errors retain
/// XX000; a SQLSTATE or arbitrary SQL text embedded in a message is not trusted.
pub(crate) fn sqlstate(error: &crate::conn::ConnError) -> &'static str {
    use crate::conn::ConnError;
    match error {
        ConnError::PgInt4(error) => error.sqlstate(),
        ConnError::PgBool(error) => error.sqlstate(),
        ConnError::PgNumeric(error) => error.sqlstate(),
        ConnError::PgTemporal(error) => error.sqlstate(),
        ConnError::PgUuid(error) => error.sqlstate(),
        ConnError::PgJson(error) => error.sqlstate(),
        ConnError::PgFloat4(error) => error.sqlstate(),
        ConnError::PgFloat8(error) => error.sqlstate(),
        ConnError::PgText(error) => error.sqlstate(),
        ConnError::PgArray(error) => error.state,
        ConnError::PgFunction(error) => error.state,
        ConnError::AccessDenied { .. } => "28000",
        ConnError::UnsupportedCommand(_) => "0A000",
        ConnError::ServerShutdown => "57P01",
        ConnError::MalformedPacket(_) | ConnError::UnsupportedProtocol => "08P01",
        ConnError::Session(message) => {
            if message == "PostgreSQL ESCAPE expression evaluation is unsupported"
                || message == "DML RETURNING is unsupported by the PostgreSQL listener"
                || message.starts_with("PostgreSQL RETURNING ")
                // Session evaluation adds context around the formal factory error.
                || (message.contains("builtin function '")
                    && message.ends_with("' is registered but its complete implementation is not linked"))
            {
                "0A000"
            } else if message == "PG catalog row limit exceeded (16384 rows)"
                || message == "PG catalog join work limit exceeded (100000 comparisons)"
            {
                "54000"
            } else if message == "PG oid conversion out of range"
                || message == "PG object ID exceeds the supported OID range"
            {
                "22003"
            } else if message == "invalid PG oid input" || message == "invalid PG regclass name" {
                "22P02"
            } else if message == "ambiguous PG index relation name" {
                "42725"
            } else if message == "frame offset must not be null" {
                "22004"
            } else if message == "frame offset must not be negative" {
                "22013"
            } else if message
                == "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column"
                || message == "GROUPS mode requires an ORDER BY clause"
            {
                "42601"
            } else if message == "numeric RANGE requires a numeric ORDER BY key" {
                "0A000"
            } else if message == "invalid window frame bounds" {
                "42601"
            } else if message == "no unique constraint matching PostgreSQL ON CONFLICT target" {
                "42704"
            } else if message.starts_with("[kv:1062]") || message.starts_with("Duplicate entry ") {
                "23505"
            } else if message == "PostgreSQL int2not requires a smallint argument"
                || message == "PostgreSQL int4not requires an integer argument"
                || message == "PostgreSQL int8not requires a bigint argument"
            {
                "42883"
            } else if message.starts_with("function ") && message.ends_with(" does not exist") {
                "42883"
            } else if message
                .rsplit_once("unsupported scalar function ")
                .is_some_and(|(_, name)| {
                    // The relational evaluator also owns kernels outside this table.
                    // Only a completely absent name qualifies as undefined_function.
                    astersql_expression::formal_registry::resolve_function_class(
                        name,
                        astersql_parser_ast::SqlDialect::PostgreSQL,
                    )
                    .is_none()
                })
            {
                "42883"
            } else if message.starts_with("Unknown column ") {
                "42703"
            } else if message.starts_with("Table ") && message.ends_with(" doesn't exist") {
                "42P01"
            } else if message.starts_with("Unknown database ") {
                "3D000"
            } else if message.contains("[executor:1317]")
                || message.eq_ignore_ascii_case("Query execution was interrupted")
            {
                "57014"
            } else {
                "XX000"
            }
        }
        _ => "XX000",
    }
}
