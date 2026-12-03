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
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};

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
