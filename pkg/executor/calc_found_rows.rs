// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::adapter::{
    AdapterResult, CascadeBatch, ChunkConfig, ExecExecutor, ExecutionContext, SchemaColumn,
};
use astersql_errors as errors;
use astersql_util_chunk as chunk;
use std::time::Duration;

#[derive(PartialEq)]
enum Phase {
    Closed,
    Data,
    Count,
    Done,
    Failed,
}

/// Exclusive mutable access serializes Next and Close. Each child owns its
/// materialized state and only the active child needs closing on failure.
pub struct CalcFoundRowsExec {
    data: Box<dyn ExecExecutor>,
    count: Box<dyn ExecExecutor>,
    phase: Phase,
    total: Option<u64>,
}

impl CalcFoundRowsExec {
    pub fn new(data: Box<dyn ExecExecutor>, count: Box<dyn ExecExecutor>) -> Self {
        Self {
            data,
            count,
            phase: Phase::Closed,
            total: None,
        }
    }
}

impl ExecExecutor for CalcFoundRowsExec {
    fn Open(&mut self) -> AdapterResult {
        self.total = None;
        self.phase = Phase::Data;
        self.data.Open()
    }
    fn Close(&mut self) -> AdapterResult {
        match std::mem::replace(&mut self.phase, Phase::Closed) {
            Phase::Data => self.data.Close(),
            Phase::Count => self.count.Close(),
            _ => Ok(()),
        }
    }
    fn Next(&mut self, output: &mut chunk::Chunk) -> AdapterResult {
        self.NextWithContext(&ExecutionContext::default(), output)
    }
    fn NextWithContext(
        &mut self,
        ctx: &ExecutionContext,
        output: &mut chunk::Chunk,
    ) -> AdapterResult {
        output.Reset();
        match self.phase {
            Phase::Done => return Ok(()),
            Phase::Data => (),
            _ => return Err(errors::New("query execution was interrupted")),
        }
        let check = || -> AdapterResult {
            if let Some(killer) = &ctx.sql_killer {
                killer.HandleSignal()?;
            }
            Ok(())
        };
        check()?;
        self.data.NextWithContext(ctx, output)?;
        if output.NumRows() != 0 {
            return Ok(());
        }
        self.phase = Phase::Failed;
        self.data.Close()?;
        check()?;
        self.phase = Phase::Count;
        self.count.Open()?;
        let mut result = self.count.NewChunk();
        self.count.NextWithContext(ctx, &mut result)?;
        check()?;
        if result.NumRows() != 1 || result.NumCols() == 0 || result.GetRow(0).IsNull(0) {
            return Err(errors::New(
                "SQL_CALC_FOUND_ROWS count plan did not produce a count",
            ));
        }
        let total = result.GetRow(0).GetInt64(0) as u64;
        self.phase = Phase::Failed;
        self.count.Close()?;
        check()?;
        self.total = Some(total);
        self.phase = Phase::Done;
        Ok(())
    }
    fn FoundRows(&self) -> Option<u64> {
        self.total
    }
    fn ScannedRows(&self) -> usize {
        self.data.ScannedRows() + self.count.ScannedRows()
    }
    fn Detach(&mut self) -> Option<Box<dyn ExecExecutor>> {
        None
    }
    fn ChunkConfig(&self) -> ChunkConfig {
        self.data.ChunkConfig()
    }
    fn NewChunk(&self) -> chunk::Chunk {
        self.data.NewChunk()
    }
    fn Schema(&self) -> &[SchemaColumn] {
        self.data.Schema()
    }
    fn CalculateNoDelay(&self) -> bool {
        false
    }
    fn IsWriteExecutor(&self) -> bool {
        false
    }
    fn CheckForeignKeys(&mut self) -> AdapterResult {
        self.data.CheckForeignKeys()
    }
    fn TakeForeignKeyCascades(&mut self) -> Vec<Box<dyn CascadeBatch>> {
        self.data.TakeForeignKeyCascades()
    }
    fn HasForeignKeyCascades(&self) -> bool {
        self.data.HasForeignKeyCascades()
    }
    fn PrepareFKCascadeContext(&mut self) {
        self.data.PrepareFKCascadeContext()
    }
    fn AddFKCheckLockDuration(&mut self, duration: Duration) {
        self.data.AddFKCheckLockDuration(duration)
    }
}
