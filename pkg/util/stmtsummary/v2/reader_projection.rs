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

//! 历史语句摘要 JSON 的文本字段投影。
//!
//! 未请求的 SQL/计划字符串在进入 `StmtRecord` 的 typed serde 解码前被替换为空字符串，
//! 从而保留其它字段的完整校验、重复键与错误语义，同时避免分配大文本内容。

#![allow(non_snake_case)]

use crate::{
    BinaryPlan, BindingDigestTextStr, DigestTextStr, PlanCacheUnqualifiedLastReasonStr, PlanHint,
    PlanStr, PrevSampleTextStr, QuerySampleTextStr, model,
};
use serde::de::{Error as _, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::fmt;

const PROJECTED_NORMALIZED_SQL: u8 = 1 << 0;
const PROJECTED_BINDING_SQL: u8 = 1 << 1;
const PROJECTED_SAMPLE_SQL: u8 = 1 << 2;
const PROJECTED_PREV_SQL: u8 = 1 << 3;
const PROJECTED_SAMPLE_PLAN: u8 = 1 << 4;
const PROJECTED_SAMPLE_BINARY_PLAN: u8 = 1 << 5;
const PROJECTED_PLAN_HINT: u8 = 1 << 6;
const PROJECTED_PLAN_CACHE_UNQUALIFIED_LAST_REASON: u8 = 1 << 7;
const PROJECTED_ALL_TEXT: u8 = PROJECTED_NORMALIZED_SQL
    | PROJECTED_BINDING_SQL
    | PROJECTED_SAMPLE_SQL
    | PROJECTED_PREV_SQL
    | PROJECTED_SAMPLE_PLAN
    | PROJECTED_SAMPLE_BINARY_PLAN
    | PROJECTED_PLAN_HINT
    | PROJECTED_PLAN_CACHE_UNQUALIFIED_LAST_REASON;

// The snake-case names are the Go persisted format. The Rust port historically
// serialized most acronym-bearing fields with their struct spelling, so readers
// must project both forms without rewriting unrelated persisted-field behavior.
const PROJECTED_TEXT_FIELDS: [(&str, &str, u8); 8] = [
    ("normalized_sql", "NormalizedSQL", PROJECTED_NORMALIZED_SQL),
    ("binding_sql", "BindingSQL", PROJECTED_BINDING_SQL),
    ("sample_sql", "SampleSQL", PROJECTED_SAMPLE_SQL),
    ("prev_sql", "PrevSQL", PROJECTED_PREV_SQL),
    ("sample_plan", "SamplePlan", PROJECTED_SAMPLE_PLAN),
    (
        "sample_binary_plan",
        "SampleBinaryPlan",
        PROJECTED_SAMPLE_BINARY_PLAN,
    ),
    ("plan_hint", "PlanHint", PROJECTED_PLAN_HINT),
    (
        "plan_cache_unqualified_last_reason",
        "PlanCacheUnqualifiedLastReason",
        PROJECTED_PLAN_CACHE_UNQUALIFIED_LAST_REASON,
    ),
];

/// 不同请求列对应的文本字段位图；值可复制，无需 Go `reflect.StructOf` 的类型缓存。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StmtRecordProjection {
    selected: u8,
}

/// 根据查询列创建文本投影；请求全部八个文本字段时保留现有完整解码快路。
pub(crate) fn makeStmtRecordProjection(
    columns: &[model::ColumnInfo],
) -> Option<StmtRecordProjection> {
    let mut selected = 0_u8;
    for column in columns {
        selected |= match column.Name.O.as_str() {
            DigestTextStr => PROJECTED_NORMALIZED_SQL,
            BindingDigestTextStr => PROJECTED_BINDING_SQL,
            QuerySampleTextStr => PROJECTED_SAMPLE_SQL,
            PrevSampleTextStr => PROJECTED_PREV_SQL,
            // PLAN 解码失败日志会同时读取 normalized SQL。
            PlanStr => PROJECTED_SAMPLE_PLAN | PROJECTED_NORMALIZED_SQL,
            BinaryPlan => PROJECTED_SAMPLE_BINARY_PLAN,
            PlanHint => PROJECTED_PLAN_HINT,
            PlanCacheUnqualifiedLastReasonStr => PROJECTED_PLAN_CACHE_UNQUALIFIED_LAST_REASON,
            _ => 0,
        };
    }
    (selected != PROJECTED_ALL_TEXT).then_some(StmtRecordProjection { selected })
}

impl StmtRecordProjection {
    /// 扫描顶层对象并把未请求的合法字符串替换为 `""`。
    ///
    /// 其它值保留原始 JSON，因此非字符串、`null`、重复键、未知字段和所有非文本字段
    /// 仍由标准 `StmtRecord` 解码器按完整路径校验。非法 UTF-8 沿用历史读取边界的
    /// replacement-character 兼容行为。
    pub(crate) fn project(&self, raw: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
        let text = String::from_utf8_lossy(raw);
        let mut decoder = serde_json::Deserializer::from_str(&text);
        let output = serde::Deserializer::deserialize_map(
            &mut decoder,
            ProjectionVisitor {
                selected: self.selected,
                // Narrow queries should not reserve space for discarded 32 KiB+
                // SQL/plan strings. Selected strings grow the buffer on demand.
                capacity: raw.len().min(4 * 1024),
            },
        )?;
        decoder.end()?;
        Ok(output)
    }

    #[cfg(test)]
    pub(crate) fn selectedMask(&self) -> u8 {
        self.selected
    }
}

struct ProjectionVisitor {
    selected: u8,
    capacity: usize,
}

impl<'de> Visitor<'de> for ProjectionVisitor {
    type Value = Vec<u8>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a persisted statement summary JSON object")
    }

    fn visit_map<A>(self, mut input: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut output = Vec::with_capacity(self.capacity);
        output.push(b'{');
        let mut first = true;
        while let Some(key) = input.next_key::<Cow<'de, str>>()? {
            let value = input.next_value::<&'de RawValue>()?;
            if !first {
                output.push(b',');
            }
            first = false;
            serde_json::to_writer(&mut output, key.as_ref()).map_err(A::Error::custom)?;
            output.push(b':');
            let discarded = projectedTextField(key.as_ref())
                .is_some_and(|bit| self.selected & bit == 0)
                && value
                    .get()
                    .as_bytes()
                    .iter()
                    .copied()
                    .find(|byte| !matches!(*byte, b' ' | b'\t' | b'\n' | b'\r'))
                    == Some(b'"');
            if discarded {
                output.extend_from_slice(b"\"\"");
            } else {
                output.extend_from_slice(value.get().as_bytes());
            }
        }
        output.push(b'}');
        Ok(output)
    }
}

fn projectedTextField(name: &str) -> Option<u8> {
    if name.eq_ignore_ascii_case("sample_s_q_l") {
        return Some(PROJECTED_SAMPLE_SQL);
    }
    PROJECTED_TEXT_FIELDS
        .iter()
        .find_map(|(json_name, rust_name, bit)| {
            (name.eq_ignore_ascii_case(json_name) || name.eq_ignore_ascii_case(rust_name))
                .then_some(*bit)
        })
}
