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

use astersql_sessiontxn::{StmtErrAfterQuery, StmtErrorHandlePoint};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StmtRetrySafety {
    Safe,
    Unsafe,
}

pub(crate) type StmtAttempt<T, E> = Result<T, (StmtRetrySafety, E)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StmtRetry {
    Transaction,
    TiFlashFallback,
}

pub(crate) struct Restore<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Restore<F> {
    pub(crate) fn new(restore: F) -> Self {
        Self(Some(restore))
    }
}

impl<F: FnOnce()> Drop for Restore<F> {
    fn drop(&mut self) {
        if let Some(restore) = self.0.take() {
            restore();
        }
    }
}

/// Classify every initial error and run at most one further attempt. The scope
/// owns temporary session state, and the protocol owns the warning timing.
pub(crate) fn run_stmt_with_retry<'a, C, T, E, G>(
    context: &'a C,
    classify: impl FnOnce(&C, StmtErrorHandlePoint, &E) -> Result<bool, E>,
    allows_fallback: impl FnOnce(&C, &E) -> Result<bool, E>,
    enter: impl FnOnce(&'a C, StmtRetry) -> Result<G, E>,
    mut attempt: impl FnMut(&C, Option<&E>) -> StmtAttempt<T, E>,
) -> Result<T, E> {
    let (safety, error) = match attempt(context, None) {
        Ok(result) => return Ok(result),
        Err(failure) => failure,
    };
    let retry_ready = classify(context, StmtErrAfterQuery, &error)?;
    if safety == StmtRetrySafety::Unsafe {
        return Err(error);
    }
    let retry = if retry_ready {
        StmtRetry::Transaction
    } else if allows_fallback(context, &error)? {
        StmtRetry::TiFlashFallback
    } else {
        return Err(error);
    };
    let _restore = enter(context, retry)?;
    let fallback_error = (retry == StmtRetry::TiFlashFallback).then_some(&error);
    attempt(context, fallback_error).map_err(|(_, error)| error)
}
