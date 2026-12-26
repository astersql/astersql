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

//! RU v2 raw units attributed to TiDB, TiKV, and TiFlash.

use astersql_resourcegroup::ruv2::model::{StmtUnits, StmtWeights};

use astersql_metrics::compat_prometheus::{Counter, CounterVec};
use std::sync::{Arc, Mutex, OnceLock};

pub const STATEMENT_RU_TIFLASH_MULTIPLIER: f64 = 10.0;

/// Go `statementRUFailureReason` is a terminal calculation outcome. It does
/// not assert that every remote execution detail was available.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatementRUFailureReason {
    NotFinished,
    Unsupported,
    Invalid,
    StatementError,
    Ineligible,
    Panic,
}

impl StatementRUFailureReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotFinished => "not_finished",
            Self::Unsupported => "unsupported_plan",
            Self::Invalid => "invalid_plan_or_evidence",
            Self::StatementError => "statement_error",
            Self::Ineligible => "ineligible",
            Self::Panic => "panic",
        }
    }

    pub fn status(self) -> &'static str {
        match self {
            Self::Unsupported | Self::Ineligible => "skipped",
            _ => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum StatementRUEngine {
    TiDB,
    TiKV,
    TiFlash,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum StatementRUOperator {
    Wrapper,
    Projection,
    Selection,
    Limit,
    Sort,
    TopN,
    Window,
    HashAgg,
    StreamAgg,
    HashJoin,
    MergeJoin,
    LookupJoin,
    Reader,
    LookupReader,
    UnionScan,
    Shuffle,
    RangeScan,
    PointLookup,
    Write,
    Analyze,
    Frontend,
    CopTransport,
    KVWrite,
}

const ENGINE_COUNT: usize = 3;
const OPERATOR_COUNT: usize = 23;

const INLINE_COUNT: usize = 4;
const _: () = assert!(ENGINE_COUNT * OPERATOR_COUNT <= u8::MAX as usize);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StatementRUReportEntry {
    pub(crate) engine: StatementRUEngine,
    pub(crate) operator: StatementRUOperator,
    pub(crate) units: StmtUnits,
}

/// Slots are one-based. A zero-valued observed pair still has a slot.
#[derive(Clone, Debug, PartialEq)]
pub struct StatementRUFullReport {
    pub(crate) slots: [[u8; OPERATOR_COUNT]; ENGINE_COUNT],
    pub(crate) count: u8,
    pub(crate) inline: [StatementRUReportEntry; INLINE_COUNT],
    pub(crate) overflow: Vec<StatementRUReportEntry>,
}

impl Default for StatementRUFullReport {
    fn default() -> Self {
        Self {
            slots: Default::default(),
            count: 0,
            inline: [StatementRUReportEntry {
                engine: StatementRUEngine::TiDB,
                operator: StatementRUOperator::Wrapper,
                units: StmtUnits::default(),
            }; INLINE_COUNT],
            overflow: Vec::new(),
        }
    }
}

impl StatementRUFullReport {
    pub(crate) fn entries(&self) -> impl Iterator<Item = &StatementRUReportEntry> {
        self.inline
            .iter()
            .take(self.count as usize)
            .chain(&self.overflow)
    }

    pub fn add(
        &mut self,
        engine: StatementRUEngine,
        operator: StatementRUOperator,
        units: StmtUnits,
    ) {
        let slot = &mut self.slots[engine as usize][operator as usize];
        if *slot != 0 {
            let index = (*slot - 1) as usize;
            let entry = if index < INLINE_COUNT {
                &mut self.inline[index]
            } else {
                &mut self.overflow[index - INLINE_COUNT]
            };
            entry.units = entry.units.add(units);
            return;
        }
        let entry = StatementRUReportEntry {
            engine,
            operator,
            units,
        };
        if let Some(dest) = self.inline.get_mut(self.count as usize) {
            *dest = entry;
        } else {
            self.overflow.push(entry);
        }
        self.count += 1;
        *slot = self.count;
    }

    pub fn add_operator(
        &mut self,
        engine: StatementRUEngine,
        operator: StatementRUOperator,
        mut units: StmtUnits,
    ) {
        if engine == StatementRUEngine::TiFlash {
            self.add(engine, operator, units);
            return;
        }
        let remote = StmtUnits {
            scan_bytes: units.scan_bytes,
            net_bytes: units.net_bytes,
            ..StmtUnits::default()
        };
        units.scan_bytes = 0.0;
        units.net_bytes = 0.0;
        self.add(engine, operator, units);
        if remote.scan_bytes != 0.0 || remote.net_bytes != 0.0 {
            self.add(StatementRUEngine::TiKV, operator, remote);
        }
    }

    pub fn freeze(&self, units: StmtUnits) -> Self {
        use StatementRUEngine::{TiDB, TiKV};
        use StatementRUOperator::{Frontend, KVWrite, Write};
        let pairs = [
            (
                TiDB,
                Frontend,
                true,
                StmtUnits {
                    frontend_compile_bytes: units.frontend_compile_bytes,
                    ..Default::default()
                },
            ),
            (
                TiDB,
                Write,
                units.write_statement != 0.0,
                StmtUnits {
                    write_statement: units.write_statement,
                    ..Default::default()
                },
            ),
            (
                TiKV,
                KVWrite,
                units.write_keys != 0.0 || units.write_bytes != 0.0,
                StmtUnits {
                    write_keys: units.write_keys,
                    write_bytes: units.write_bytes,
                    ..Default::default()
                },
            ),
        ];
        let missing = pairs
            .iter()
            .filter(|&&(engine, op, active, _)| {
                active && self.slots[engine as usize][op as usize] == 0
            })
            .count();
        let mut overflow =
            Vec::with_capacity((self.count as usize + missing).saturating_sub(INLINE_COUNT));
        overflow.extend_from_slice(&self.overflow);
        let mut frozen = Self {
            slots: self.slots,
            count: self.count,
            inline: self.inline,
            overflow,
        };
        for (engine, op, active, value) in pairs {
            if active {
                frozen.add(engine, op, value);
            }
        }
        frozen
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StatementRUComputeUnits {
    pub cpu_work: f64,
    pub hash_state_rows: f64,
    pub operator_num: f64,
    pub join_output_rows: f64,
    pub scan_bytes: f64,
    pub net_bytes: f64,
    pub cross_az_net_bytes: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StatementRUEngineResult {
    pub tidb: f64,
    pub tikv: f64,
    pub tiflash: f64,
}

/// Go `statementRUCalculator.engineResult`, including the distinction between
/// local operator work and remote scan/network work owned by TiKV.
pub fn statement_ru_engine_result(
    units: StmtUnits,
    compute: [StatementRUComputeUnits; 3],
    weights: StmtWeights,
) -> StatementRUEngineResult {
    let [tidb, tikv, tiflash] = compute;
    let tiflash_ru = statement_ru_tiflash_ru(tiflash, weights);
    StatementRUEngineResult {
        tidb: weights.cpu_work * tidb.cpu_work
            + weights.hash_state_row * tidb.hash_state_rows
            + weights.operator_num * tidb.operator_num
            + weights.join_output_row * (units.join_output_rows - tiflash.join_output_rows)
            + weights.frontend_compile_byte * units.frontend_compile_bytes
            + weights.write_statement * units.write_statement,
        tikv: weights.cpu_work * tikv.cpu_work
            + weights.hash_state_row * tikv.hash_state_rows
            + weights.operator_num * tikv.operator_num
            + weights.scan_byte * (units.scan_bytes - tiflash.scan_bytes)
            + weights.net_byte * (units.net_bytes - tiflash.net_bytes)
            + weights.write_key * units.write_keys
            + weights.write_byte * units.write_bytes,
        tiflash: tiflash_ru,
    }
}

/// Raw TiFlash RU shared by engine attribution and per-occurrence EXPLAIN.
pub fn statement_ru_tiflash_ru(tiflash: StatementRUComputeUnits, weights: StmtWeights) -> f64 {
    weights.cpu_work * tiflash.cpu_work
        + weights.hash_state_row * tiflash.hash_state_rows
        + weights.operator_num * tiflash.operator_num
        + weights.join_output_row * tiflash.join_output_rows
        + weights.scan_byte * tiflash.scan_bytes
        + weights.net_byte * tiflash.net_bytes
        + weights.cross_az_net_byte * tiflash.cross_az_net_bytes
}

const UNIT_COUNT: usize = 11;
struct UnitCounters {
    vector: CounterVec,
    identity: usize,
    handles: [[[OnceLock<Counter>; UNIT_COUNT]; OPERATOR_COUNT]; ENGINE_COUNT],
}

// Keep the vector alive with its handles, including during concurrent replacement.
fn unit_counters(vector: CounterVec) -> Arc<UnitCounters> {
    static CURRENT: Mutex<Option<Arc<UnitCounters>>> = Mutex::new(None);
    let identity = astersql_metrics::ru_v2::unit_vector_identity(&vector);
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cache) = current.as_ref().filter(|c| c.identity == identity) {
        return Arc::clone(cache);
    }
    let cache = Arc::new(UnitCounters {
        vector,
        identity,
        handles: Default::default(),
    });
    *current = Some(Arc::clone(&cache));
    cache
}

/// Go full-mode labels are bounded independently of SQL and plan identifiers.
pub fn publish_statement_ru_full_metrics(
    sink: &dyn crate::statement_ru_result::StatementRUPublicationSink,
    snapshot: &crate::statement_ru_result::StatementRUFinalizedSnapshot,
) {
    const ENGINES: [&str; 3] = ["tidb", "tikv", "tiflash"];
    const OPERATORS: [&str; 23] = [
        "wrapper",
        "projection",
        "selection",
        "limit",
        "sort",
        "topn",
        "window",
        "hash_agg",
        "stream_agg",
        "hash_join",
        "merge_join",
        "lookup_join",
        "reader",
        "lookup_reader",
        "union_scan",
        "shuffle",
        "range_scan",
        "point_lookup",
        "write",
        "analyze",
        "sql_frontend",
        "coprocessor",
        "kv_write",
    ];
    let Some(report) = &snapshot.report else {
        return;
    };
    let cache = sink.unit_vector().map(unit_counters);
    for entry in report.entries() {
        let engine = entry.engine as usize;
        let operator = entry.operator as usize;
        let units = &entry.units;
        let values: [(&str, f64); UNIT_COUNT] = [
            ("cpu_work", units.cpu_work),
            ("scan_bytes", units.scan_bytes),
            ("net_bytes", units.net_bytes),
            ("cross_az_net_bytes", units.cross_az_net_bytes),
            ("frontend_compile_bytes", units.frontend_compile_bytes),
            ("hash_state_rows", units.hash_state_rows),
            ("join_output_rows", units.join_output_rows),
            ("write_statement", units.write_statement),
            ("operator_num", units.operator_num),
            ("write_keys", units.write_keys),
            ("write_bytes", units.write_bytes),
        ];
        for (id, (name, value)) in values.into_iter().enumerate() {
            if value == 0.0 {
                continue;
            }
            if let Some(cache) = &cache {
                cache.handles[engine][operator][id]
                    .get_or_init(|| {
                        cache.vector.with_label_values(&[
                            ENGINES[engine],
                            OPERATORS[operator],
                            name,
                        ])
                    })
                    .inc_by(value);
            } else {
                sink.unit(ENGINES[engine], OPERATORS[operator], name, value);
            }
        }
    }
    sink.statement("success", snapshot.calibration_state.label());
}
