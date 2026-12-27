// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

//! Executor query path shared with DXF without depending on the executor facade.
#![allow(non_snake_case)]
use astersql_dxf_framework_taskexecutor_execute as execute;
use astersql_errors as errors;
use astersql_executor_importer as importer;
use astersql_lightning_backend_encode::Datum;
use astersql_resourcemanager_pool_workerpool::Context as PoolContext;
use std::sync::{Arc, mpsc};
use std::time::Duration;

pub type SelectRows = Box<dyn Iterator<Item = Vec<Datum>>>;

/// Session implementations restore the submitter's snapshot and return SELECT rows.
/// The executor owns batching, row IDs, cancellation and output channel lifetime.
pub trait QuerySession: Send + Sync {
    fn SelectAtSnapshot(
        &self,
        source: &importer::QuerySource,
        statement: &str,
        column_count: usize,
        memory_quota: i64,
    ) -> Result<SelectRows, errors::SharedError>;
}

pub fn RunImportQuery(
    session: &dyn QuerySession,
    context: execute::Context,
    source: Arc<importer::QuerySource>,
    statement: &str,
    column_count: usize,
    memory_quota: i64,
    output: QueryChunkSender,
) -> Result<(), errors::SharedError> {
    let check_cancelled = || {
        if context.is_cancelled() || output.IsCancelled() {
            Err(errors::New("import query was cancelled"))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let mut selected = session.SelectAtSnapshot(&source, statement, column_count, memory_quota)?;
    let mut row_id_offset = 0_i64;
    loop {
        check_cancelled()?;
        let rows: Vec<_> = selected.by_ref().take(1024).collect();
        if rows.is_empty() {
            return Ok(());
        }
        let count = rows.len() as i64;
        output.send(
            importer::QueryChunk {
                rows,
                row_id_offset,
            },
            &context,
        )?;
        row_id_offset = row_id_offset.wrapping_add(count);
    }
}

/// 查询生产者使用的可取消有界发送端。
#[derive(Clone)]
pub struct QueryChunkSender {
    sender: mpsc::SyncSender<importer::QueryChunk>,
    context: PoolContext,
}

impl QueryChunkSender {
    pub fn New(sender: mpsc::SyncSender<importer::QueryChunk>, context: PoolContext) -> Self {
        Self { sender, context }
    }

    pub fn IsCancelled(&self) -> bool {
        self.context.IsCancelled()
    }

    fn send(
        &self,
        mut chunk: importer::QueryChunk,
        context: &execute::Context,
    ) -> Result<(), errors::SharedError> {
        loop {
            if context.is_cancelled() || self.context.IsCancelled() {
                return Err(errors::New("import query was cancelled"));
            }
            match self.sender.try_send(chunk) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(pending)) => {
                    chunk = pending;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(errors::New("import query output was closed"));
                }
            }
        }
    }
}

#[cfg(test)]
mod query_test;
