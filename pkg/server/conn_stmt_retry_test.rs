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

use super::conn_stmt_retry::*;
use crate::conn::{
    AuthRequest, CancellationToken, ColumnInfo, Command, CompressionAlgorithm, ConnError,
    ConnResult, PreparedMetadata, QueryResult, SessionProcessSnapshot, SessionState, TiDBContext,
    Value,
};
use crate::conn_stmt_test::sql_response_connection_with_capability;
use std::cell::Cell;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[test]
fn TestTextFallbackReusesWarningBuffer() {
    let warning = |level: &str, code: &str, message: &str| {
        [level, code, message]
            .map(|part| Value::Text(part.into()))
            .to_vec()
    };
    let cases = [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
    ];
    for (parser_warning, previous_warning, batch) in cases {
        let (conn, _peer, packets) = sql_response_connection_with_capability(1 << 16);
        conn.dispatch(b"\x03set @@tidb_allow_fallback_to_tikv='tiflash'")
            .unwrap();
        conn.dispatch(b"\x03set @@sql_mode='ERROR_FOR_DIVISION_BY_ZERO'")
            .unwrap();
        let context = conn.getCtx().unwrap().unwrap();
        let previous = if previous_warning {
            b"\x03set @@session.tidb_merge_partition_stats_concurrency=4".as_slice()
        } else {
            b"\x03select 1"
        };
        conn.dispatch(previous).unwrap();
        assert_eq!(context.state().warning_count, u16::from(previous_warning));
        context.stmt_retry_fault_for_test("Execute", vec![1 + usize::from(batch)], vec![]);
        packets.lock().unwrap().packets.clear();

        let hint = if parser_warning {
            "/*+ unknown_hint() */ "
        } else {
            ""
        };
        let preceding = if batch {
            "select /*+ preceding_hint() */ 1; "
        } else {
            ""
        };
        let sql = format!("{preceding}select {hint}1/0, 2/0, 3/0");
        conn.dispatch(&[&[Command::Query as u8], sql.as_bytes()].concat())
            .unwrap();
        let events = context.result_events_for_test();
        let engines: Vec<_> = events
            .iter()
            .filter_map(|event| event.strip_prefix("TiFlash "))
            .collect();
        if batch {
            assert_eq!(engines, ["enabled", "enabled", "disabled"]);
        } else {
            assert_eq!(engines, ["enabled", "disabled"]);
        }
        assert!(context.tiflash_enabled_for_test());

        let expected_count = 4 + u16::from(parser_warning) + u16::from(batch);
        assert_eq!(context.state().warning_count, expected_count);
        let eof = packets.lock().unwrap().packets.last().unwrap().clone();
        assert_eq!(eof[0], 0xfe);
        assert_eq!(u16::from_le_bytes([eof[1], eof[2]]), expected_count);
        let rows = context
            .execute_query("show warnings", false, &CancellationToken::new())
            .unwrap()
            .pop()
            .unwrap()
            .rows;
        assert_eq!(rows.len(), usize::from(expected_count), "{rows:?}");
        assert!(
            rows.iter().all(|row| row[1] != Value::Text("1287".into())),
            "{rows:?}"
        );
        for row in &rows[..3] {
            assert_eq!(
                *row,
                warning("Warning", "1365", "Division by 0"),
                "{rows:?}"
            );
        }
        for row in &rows[3..rows.len() - 1] {
            assert_eq!(row[0], Value::Text("Warning".into()));
            assert!(
                matches!(&row[2], Value::Text(message) if message.to_ascii_lowercase().contains("hint")),
                "{rows:?}"
            );
        }
        assert_eq!(
            rows.last().unwrap(),
            &warning("Error", "9012", "TiFlash server timeout")
        );
        conn.Close().unwrap();
    }
}

struct LoadDataAttemptSession {
    session: Arc<dyn TiDBContext>,
    error: ConnError,
    retry_ready: bool,
    attempts: AtomicUsize,
    classifications: AtomicUsize,
}

impl TiDBContext for LoadDataAttemptSession {
    fn local_infile_path(&self, sql: &str) -> ConnResult<Option<String>> {
        self.session.local_infile_path(sql)
    }

    fn split_mysql_query(
        &self,
        sql: &str,
        multi: bool,
        cancel: &CancellationToken,
    ) -> ConnResult<Option<Vec<String>>> {
        self.session.split_mysql_query(sql, multi, cancel)
    }

    fn execute_local_infile(
        &self,
        sql: &str,
        data: Vec<u8>,
        cancel: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        assert!(data.is_empty());
        self.attempts.fetch_add(1, Ordering::Relaxed);
        drop(self.session.execute_local_infile(sql, data, cancel)?);
        Err(self.error.clone())
    }

    fn execute_query(
        &self,
        sql: &str,
        _: bool,
        _: &CancellationToken,
    ) -> ConnResult<Vec<QueryResult>> {
        assert!(sql.starts_with("load data infile "));
        self.attempts.fetch_add(1, Ordering::Relaxed);
        Err(self.error.clone())
    }

    fn classify_statement_error(
        &self,
        _: &CancellationToken,
        point: astersql_sessiontxn::StmtErrorHandlePoint,
        error: &ConnError,
    ) -> ConnResult<bool> {
        assert_eq!(point, astersql_sessiontxn::StmtErrAfterQuery);
        assert_eq!(error, &self.error);
        self.classifications.fetch_add(1, Ordering::Relaxed);
        Ok(self.retry_ready)
    }

    fn allows_tiflash_fallback(&self) -> ConnResult<bool> {
        self.session.allows_tiflash_fallback()
    }

    fn set_tiflash_fallback_active(&self, active: bool) -> ConnResult<()> {
        self.session.set_tiflash_fallback_active(active)
    }

    fn state(&self) -> SessionState {
        self.session.state()
    }
    fn set_connection_status(&self, status: i32) {
        self.session.set_connection_status(status);
    }
    fn wait_timeout(&self) -> Duration {
        self.session.wait_timeout()
    }
    fn in_transaction(&self) -> bool {
        self.session.in_transaction()
    }
    fn set_process_info(&self, sql: &str, command: u8) {
        self.session.set_process_info(sql, command);
    }
    fn clear_process_info(&self) {
        self.session.clear_process_info();
    }
    fn cancel(&self) {
        self.session.cancel();
    }
    fn close(&self) -> ConnResult<()> {
        self.session.close()
    }
    fn last_statement(&self) -> String {
        self.session.last_statement()
    }
    fn process_snapshot(&self) -> SessionProcessSnapshot {
        self.session.process_snapshot()
    }
    fn auth_plugin_for_user(&self, _: &str, _: &str) -> ConnResult<String> {
        unreachable!()
    }
    fn authenticate(&self, _: &AuthRequest) -> ConnResult<()> {
        unreachable!()
    }
    fn set_compression(&self, _: CompressionAlgorithm, _: i32) {
        unreachable!()
    }
    fn is_connection_admin(&self) -> bool {
        self.session.is_connection_admin()
    }
    fn execute_init_connect(&self, _: &str) -> ConnResult<()> {
        unreachable!()
    }
    fn use_db(&self, _: &str, _: &CancellationToken) -> ConnResult<()> {
        unreachable!()
    }
    fn field_list(&self, _: &str, _: &str) -> ConnResult<Vec<ColumnInfo>> {
        unreachable!()
    }
    fn prepare_statement(&self, _: &str, _: &CancellationToken) -> ConnResult<PreparedMetadata> {
        unreachable!()
    }
    fn execute_prepared_statement(
        &self,
        _: u32,
        _: &[crate::conn_stmt::BinaryParam],
        _: &CancellationToken,
    ) -> ConnResult<QueryResult> {
        unreachable!()
    }
    fn close_prepared_statement(&self, _: u32) -> ConnResult<()> {
        unreachable!()
    }
    fn execute_command(
        &self,
        _: Command,
        _: &[u8],
        _: &CancellationToken,
    ) -> ConnResult<Option<QueryResult>> {
        unreachable!()
    }
    fn change_user(&self, _: &[u8], _: &CancellationToken) -> ConnResult<()> {
        unreachable!()
    }
    fn reset_connection(&self, _: &CancellationToken) -> ConnResult<()> {
        unreachable!()
    }
}

#[test]
fn TestLoadDataLocalRetrySafety() {
    for (name, local, retry_ready, timeout, attempts) in [
        ("transaction retry", true, true, false, 1),
        ("TiFlash fallback", true, false, true, 1),
        ("server file", false, false, false, 1),
        ("server file can retry", false, true, false, 2),
    ] {
        let (conn, mut peer, packets) = sql_response_connection_with_capability(1 << 7);
        conn.dispatch(b"\x03set @@tidb_allow_fallback_to_tikv='tiflash'")
            .unwrap();
        let session = conn.getCtx().unwrap().unwrap();
        assert!(session.allows_tiflash_fallback().unwrap(), "{name}");
        let context = Arc::new(LoadDataAttemptSession {
            session,
            error: if timeout {
                ConnError::TiFlashServerTimeout("TiFlash server timeout".into())
            } else {
                ConnError::Session("execution failed".into())
            },
            retry_ready,
            attempts: AtomicUsize::new(0),
            classifications: AtomicUsize::new(0),
        });
        conn.SetCtx(Some(context.clone())).unwrap();
        {
            let mut fault = packets.lock().unwrap();
            fault.packets.clear();
            // dispatch bypasses the command loop's sequence reset.
            fault.reset_sequence_on_next_write = true;
        }
        let sql = if local {
            // As in the Go fixture, the client terminates its response with an
            // empty sequence-1 packet after the sequence-0 infile request.
            peer.write_all(&[0, 0, 0, 1]).unwrap();
            b"\x03load data local infile 'file.csv' into table response_t".as_slice()
        } else {
            b"\x03load data infile 'file.csv' into table response_t"
        };
        assert_eq!(conn.dispatch(sql), Err(context.error.clone()), "{name}");
        assert_eq!(context.attempts.load(Ordering::Relaxed), attempts, "{name}");
        assert_eq!(context.classifications.load(Ordering::Relaxed), 1, "{name}");
        if local {
            assert_eq!(
                packets.lock().unwrap().packets.as_slice(),
                [b"\xfbfile.csv".to_vec()],
                "{name}"
            );
            let error = context
                .session
                .execute_query(
                    std::str::from_utf8(&sql[1..]).unwrap(),
                    false,
                    &CancellationToken::new(),
                )
                .err()
                .expect("LOCAL INFILE reader must not survive execution");
            assert!(
                error.to_string().contains("failed to read local infile"),
                "{name}: {error}"
            );
        } else {
            assert!(packets.lock().unwrap().packets.is_empty(), "{name}");
        }
        conn.Close().unwrap();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Error {
    Query,
    WrappedTimeout,
    Transaction,
}

#[derive(Default)]
struct Session {
    retrying: Cell<bool>,
    tiflash: Cell<bool>,
}

impl Session {
    fn enter(&self, retry: StmtRetry) -> Result<impl Drop + '_, Error> {
        let (field, active) = match retry {
            StmtRetry::Transaction => (&self.retrying, true),
            StmtRetry::TiFlashFallback => (&self.tiflash, false),
        };
        let original = field.replace(active);
        Ok(Restore::new(move || field.set(original)))
    }
}

#[test]
fn TestRunStmtWithRetry() {
    use Error::{Query, Transaction, WrappedTimeout};
    use StmtRetry::{TiFlashFallback, Transaction as RetryTxn};
    use StmtRetrySafety::{Safe, Unsafe};

    let cases = [
        (
            "success",
            None,
            Unsafe,
            Ok(false),
            false,
            None,
            None,
            Ok(()),
        ),
        (
            "unclassified error",
            Some(Query),
            Safe,
            Ok(false),
            false,
            None,
            None,
            Err(Query),
        ),
        (
            "transaction replaces unsafe error",
            Some(Query),
            Unsafe,
            Err(Transaction),
            false,
            None,
            None,
            Err(Transaction),
        ),
        (
            "transaction retry",
            Some(Query),
            Safe,
            Ok(true),
            false,
            Some(RetryTxn),
            None,
            Ok(()),
        ),
        (
            "transaction retry after output prohibited",
            Some(Query),
            Unsafe,
            Ok(true),
            false,
            None,
            None,
            Err(Query),
        ),
        (
            "transaction retry takes precedence",
            Some(WrappedTimeout),
            Safe,
            Ok(true),
            true,
            Some(RetryTxn),
            None,
            Ok(()),
        ),
        (
            "no fallback after transaction retry",
            Some(Query),
            Safe,
            Ok(true),
            true,
            Some(RetryTxn),
            Some(WrappedTimeout),
            Err(WrappedTimeout),
        ),
        (
            "wrapped timeout fallback",
            Some(WrappedTimeout),
            Safe,
            Ok(false),
            true,
            Some(TiFlashFallback),
            None,
            Ok(()),
        ),
        (
            "fallback after output prohibited",
            Some(WrappedTimeout),
            Unsafe,
            Ok(false),
            true,
            None,
            None,
            Err(WrappedTimeout),
        ),
        (
            "fallback disabled",
            Some(WrappedTimeout),
            Safe,
            Ok(false),
            false,
            None,
            None,
            Err(WrappedTimeout),
        ),
        (
            "non-timeout cannot fallback",
            Some(Query),
            Safe,
            Ok(false),
            true,
            None,
            None,
            Err(Query),
        ),
        (
            "transaction replaces timeout",
            Some(WrappedTimeout),
            Safe,
            Err(Transaction),
            true,
            None,
            None,
            Err(Transaction),
        ),
        (
            "failed fallback is final",
            Some(WrappedTimeout),
            Safe,
            Ok(false),
            true,
            Some(TiFlashFallback),
            Some(WrappedTimeout),
            Err(WrappedTimeout),
        ),
    ];
    for (name, first, safety, advice, allowed, retry, second, want) in cases {
        let session = Session {
            tiflash: Cell::new(true),
            ..Session::default()
        };
        let attempts = Cell::new(0);
        let classifications = Cell::new(0);
        let result = run_stmt_with_retry(
            &session,
            |context, point, error| {
                assert!(std::ptr::eq(context, &session));
                assert_eq!(point, astersql_sessiontxn::StmtErrAfterQuery);
                assert_eq!(Some(error), first.as_ref(), "{name}");
                classifications.set(classifications.get() + 1);
                advice
            },
            |_, error| Ok(allowed && *error == WrappedTimeout),
            |context, mode| context.enter(mode),
            |context, warning| {
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt == 1 {
                    assert_eq!(warning, None, "{name}");
                    assert!(!context.retrying.get(), "{name}");
                    assert!(context.tiflash.get(), "{name}");
                    return first.map_or(Ok(()), |error| Err((safety, error)));
                }
                assert_eq!(attempt, 2, "{name}");
                assert_eq!(context.retrying.get(), retry == Some(RetryTxn), "{name}");
                assert_eq!(
                    context.tiflash.get(),
                    retry != Some(TiFlashFallback),
                    "{name}"
                );
                assert_eq!(
                    warning,
                    first.as_ref().filter(|_| retry == Some(TiFlashFallback)),
                    "{name}"
                );
                second.map_or(Ok(()), |error| Err((Safe, error)))
            },
        );
        assert_eq!(result, want, "{name}");
        assert_eq!(attempts.get(), 1 + usize::from(retry.is_some()), "{name}");
        assert_eq!(
            classifications.get(),
            usize::from(first.is_some()),
            "{name}"
        );
        assert!(!session.retrying.get(), "{name}");
        assert!(session.tiflash.get(), "{name}");
    }
}

#[test]
fn TestRunStmtWithRetryRestoresState() {
    for fallback in [false, true] {
        for initially_set in [false, true] {
            for exit in ["success", "error", "panic"] {
                let session = Session {
                    retrying: Cell::new(initially_set),
                    tiflash: Cell::new(initially_set),
                };
                let mut attempts = 0;
                let result = catch_unwind(AssertUnwindSafe(|| {
                    run_stmt_with_retry(
                        &session,
                        |_, _, _| Ok(!fallback),
                        |_, _| Ok(true),
                        |context, mode| context.enter(mode),
                        |context, warning| {
                            attempts += 1;
                            if attempts == 1 {
                                return Err((StmtRetrySafety::Safe, Error::WrappedTimeout));
                            }
                            assert_eq!(warning, fallback.then_some(&Error::WrappedTimeout));
                            assert_eq!(context.retrying.get(), !fallback || initially_set);
                            assert_eq!(context.tiflash.get(), !fallback && initially_set);
                            match exit {
                                "panic" => std::panic::panic_any(Error::Query),
                                "error" => Err((StmtRetrySafety::Unsafe, Error::Query)),
                                _ => Ok(()),
                            }
                        },
                    )
                }));
                match exit {
                    "panic" => assert_eq!(
                        *result.unwrap_err().downcast::<Error>().unwrap(),
                        Error::Query
                    ),
                    "error" => assert_eq!(result.unwrap(), Err(Error::Query)),
                    _ => assert_eq!(result.unwrap(), Ok(())),
                }
                assert_eq!(attempts, 2);
                assert_eq!(session.retrying.get(), initially_set);
                assert_eq!(session.tiflash.get(), initially_set);
            }
        }
    }
}
