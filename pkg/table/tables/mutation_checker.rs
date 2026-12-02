// Copyright 2026 AsterSQL.
// Copyright 2021 PingCAP, Inc.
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

// 行与索引 Mutation 的数据一致性检查（对应 Go `mutation_checker.go`）。
//
// 在事务缓冲（MemBuffer）提交前，校验：索引 PUT 的 handle 与行一致、
// 索引列值与源行对应列一致。分区表、流水线 DML（pipelined DML）或无效
// staging handle 时快速跳过（与 Go 相同）。

use crate::index::INDEX_ID_MASK;
use std::collections::HashMap;
use types_dependency::datum::{
    BinaryJSON, CompareBinaryJSON, Datum as SqlDatum, DefaultStmtNoWarningContext, KindMysqlJSON,
};

/// 表、索引和分区模块复用的简化单元格类型。
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Datum {
    Null,
    Int(i64),
    Uint(u64),
    Bytes(Vec<u8>),
}

/// Mutation 标志位：PresumeKeyNotExists（假设键不存在）与 Untouched（未改动的临时索引值）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MutationFlags {
    pub presume_key_not_exists: bool,
    /// untouched 临时索引值不会提交，检查时跳过。
    pub untouched: bool,
    /// Delete marker decoded from the current element of a temporary index value.
    pub temporary_index_delete: bool,
}

/// 一次键值变更：含键、标志、值、索引 ID、可选 handle 与索引列值。
#[derive(Clone, Default)]
pub struct Mutation {
    pub key: Vec<u8>,
    pub flags: MutationFlags,
    pub value: Vec<u8>,
    pub index_id: i64,
    pub handle: Option<i64>,
    pub indexed_values: Vec<SqlDatum>,
    /// 从行 value 中实际解码出的 `(列偏移, 值)`；被省略的列不参与行一致性检查。
    pub row_values: Vec<(usize, SqlDatum)>,
}

impl Mutation {
    fn is_index_delete(&self, index_id: i64) -> bool {
        self.value.is_empty() || (self.index_id != index_id && self.flags.temporary_index_delete)
    }
}

/// 索引列布局：索引 ID 与各索引列在行中的偏移。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexLayout {
    pub id: i64,
    pub column_offsets: Vec<usize>,
    /// Row offsets of indexed columns with an array field type.
    pub array_offsets: Vec<usize>,
    pub multi_valued: bool,
}

/// 一致性检查失败原因。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConsistencyError {
    InconsistentRowValue,
    InconsistentHandle {
        row_handle: i64,
        index_handle: i64,
        index_id: i64,
    },
    InconsistentIndexedValue {
        index_id: i64,
        column_offset: usize,
    },
    MissingIndex(i64),
    DatumComparison(String),
}

/// 入口：与 Go 相同的快退条件——分区表、流水线 DML、无有效 staging handle 时不检查。
/// The same fast-exit conditions as Go: partitioned tables, pipelined DML and
/// MemBuffers without a valid staging handle cannot be checked here.
pub fn check_data_consistency(
    partitioned: bool,
    pipelined: bool,
    staging_handle: u64,
    row_to_insert: Option<&[SqlDatum]>,
    row_to_remove: Option<&[SqlDatum]>,
    row_insertion: Option<&Mutation>,
    index_mutations: &[Mutation],
    index_layouts: &HashMap<i64, IndexLayout>,
) -> Result<(), ConsistencyError> {
    // 分区表 / pipelined / 无 staging 时跳过，避免误报。
    if partitioned || pipelined || staging_handle == 0 {
        return Ok(());
    }
    if let Some(row) = row_insertion.filter(|mutation| !mutation.key.is_empty()) {
        check_handle_consistency(row, index_mutations, index_layouts)?;
    }
    check_index_keys(row_to_insert, row_to_remove, index_mutations, index_layouts)
}

/// 校验行 PUT 中实际编码的列值；未编码列与删除操作不参与比较。
///
/// 与 Go 的独立 `checkRowInsertionConsistency` 保持相同契约。顶层检查当前同 Go
/// 一样不主动调用该高开销检查，但测试和诊断路径可显式使用。
pub fn check_row_insertion_consistency(
    row_to_insert: Option<&[SqlDatum]>,
    row_insertion: &Mutation,
) -> Result<(), ConsistencyError> {
    let Some(row_to_insert) = row_to_insert else {
        return Ok(());
    };
    for (offset, decoded_value) in &row_insertion.row_values {
        let Some(input_value) = row_to_insert.get(*offset) else {
            return Err(ConsistencyError::InconsistentRowValue);
        };
        if compare_index_and_value(input_value, decoded_value, false)? != 0 {
            return Err(ConsistencyError::InconsistentRowValue);
        }
    }
    Ok(())
}

/// PUT 索引隐含同 handle 的 PUT 行；删除与 untouched 临时索引值跳过（不会提交）。
/// PUT_index implies a PUT_row with the same handle. Deletes and untouched
/// temporary-index values are skipped because they are never committed.
pub fn check_handle_consistency(
    row_insertion: &Mutation,
    index_mutations: &[Mutation],
    index_layouts: &HashMap<i64, IndexLayout>,
) -> Result<(), ConsistencyError> {
    let Some(row_handle) = row_insertion.handle else {
        return Ok(());
    };
    for mutation in index_mutations {
        // 空 value（删除）不参与提交一致性检查。
        if mutation.value.is_empty() {
            continue;
        }
        // 用 INDEX_ID_MASK 去掉临时索引标记位。
        let index_id = mutation.index_id & INDEX_ID_MASK;
        if !index_layouts.contains_key(&index_id) {
            return Err(ConsistencyError::MissingIndex(index_id));
        }
        // 确认索引存在后，跳过临时索引的 untouched 和已删除条目。
        if mutation.index_id != index_id
            && (mutation.flags.untouched || mutation.flags.temporary_index_delete)
        {
            continue;
        }
        if let Some(index_handle) = mutation.handle {
            if index_handle != row_handle {
                return Err(ConsistencyError::InconsistentHandle {
                    row_handle,
                    index_handle,
                    index_id,
                });
            }
        }
    }
    Ok(())
}

/// 逐索引比对：删除用 `row_to_remove`，写入用 `row_to_insert`，列值须与布局一致。
/// 每行每列的 MV 元素只排序一次。二分未命中时仍逐元素复查。
pub fn check_index_keys(
    row_to_insert: Option<&[SqlDatum]>,
    row_to_remove: Option<&[SqlDatum]>,
    mutations: &[Mutation],
    layouts: &HashMap<i64, IndexLayout>,
) -> Result<(), ConsistencyError> {
    let mut insert_mv_elems = MvIndexSortedElems::new();
    let mut remove_mv_elems = MvIndexSortedElems::new();
    for mutation in mutations {
        let index_id = mutation.index_id & INDEX_ID_MASK;
        let layout = layouts
            .get(&index_id)
            .ok_or(ConsistencyError::MissingIndex(index_id))?;
        // untouched 是临时索引 value 的状态；普通索引不能借此绕过检查。
        if mutation.index_id != index_id && mutation.flags.untouched {
            continue;
        }
        let (source_row, mv_elems) = if mutation.is_index_delete(index_id) {
            (row_to_remove, &mut remove_mv_elems)
        } else {
            (row_to_insert, &mut insert_mv_elems)
        };
        let Some(source_row) = source_row else {
            continue;
        };
        compare_index_data_with_mv_cache(
            layout,
            index_id,
            source_row,
            &mutation.indexed_values,
            Some(mv_elems),
        )?;
    }
    Ok(())
}

pub(super) fn compare_index_data_with_mv_cache(
    layout: &IndexLayout,
    index_id: i64,
    source_row: &[SqlDatum],
    indexed_values: &[SqlDatum],
    mut mv_elems: Option<&mut MvIndexSortedElems>,
) -> Result<(), ConsistencyError> {
    let null = SqlDatum::default();
    for (index_position, row_offset) in layout.column_offsets.iter().copied().enumerate() {
        let expected = source_row.get(row_offset).unwrap_or(&null);
        let actual = indexed_values.get(index_position).unwrap_or(&null);
        let array_column =
            expected.Kind() == KindMysqlJSON && layout.array_offsets.contains(&row_offset);
        let comparison = if array_column && layout.multi_valued {
            compare_mv_index_value(expected, actual, row_offset, mv_elems.as_deref_mut())?
        } else {
            compare_index_and_value(expected, actual, array_column)?
        };
        if comparison != 0 {
            return Err(ConsistencyError::InconsistentIndexedValue {
                index_id,
                column_offset: row_offset,
            });
        }
    }
    Ok(())
}

/// Sorted elements for one source row, keyed by its column offset.
pub(super) type MvIndexSortedElems = HashMap<usize, Vec<BinaryJSON>>;

fn compare_mv_index_value(
    row_value: &SqlDatum,
    index_value: &SqlDatum,
    column_offset: usize,
    cache: Option<&mut MvIndexSortedElems>,
) -> Result<i32, ConsistencyError> {
    // Occupied entries always represent nonempty arrays. Avoid copying the
    // original BinaryJSON datum when the cached elements already exist.
    let cached = cache
        .as_ref()
        .is_some_and(|cache| cache.contains_key(&column_offset));
    let row = (!cached).then(|| row_value.GetMysqlJSON());
    if row.as_ref().is_some_and(|row| row.GetElemCount() == 0) {
        return Ok(0);
    }
    if index_value.IsNull() {
        return Ok(-1);
    }
    let needle = index_value
        .ToMysqlJSON()
        .map_err(|error| ConsistencyError::DatumComparison(error.to_string()))?;
    if let Some(cache) = cache {
        // HashMap::entry can allocate even for a vacant lookup. Only request
        // an entry after the empty-array, NULL and conversion checks.
        let sorted = cache.entry(column_offset).or_insert_with(|| {
            let row = row.as_ref().expect("vacant cache entry has a source array");
            let mut elems: Vec<_> = (0..row.GetElemCount())
                .map(|i| row.ArrayGetElem(i))
                .collect();
            let mut scratch = vec![BinaryJSON::default(); elems.len()];
            sort_mv_elements(&mut elems, &mut scratch);
            elems
        });
        if sorted
            .binary_search_by(|elem| CompareBinaryJSON(elem, &needle).cmp(&0))
            .ok()
            .and_then(|position| sorted.get(position))
            .is_some_and(|elem| CompareBinaryJSON(elem, &needle) == 0)
        {
            return Ok(0);
        }
    }

    // Equality under mixed integer and float comparisons is not transitive.
    // A binary-search miss is resolved by the authoritative pairwise scan.
    let row = row.unwrap_or_else(|| row_value.GetMysqlJSON());
    let mut comparison = 0;
    for i in 0..row.GetElemCount() {
        comparison = CompareBinaryJSON(&row.ArrayGetElem(i), &needle);
        if comparison == 0 {
            break;
        }
    }
    Ok(comparison)
}

fn sort_mv_elements(elems: &mut [BinaryJSON], scratch: &mut [BinaryJSON]) {
    if elems.len() <= 1 {
        return;
    }
    // Rust's standard sort requires a total order and may panic here. Merge
    // with pairwise comparisons, which always terminate even with epsilon equality.
    let mid = elems.len() / 2;
    let (left, right) = elems.split_at_mut(mid);
    let (left_scratch, right_scratch) = scratch.split_at_mut(mid);
    sort_mv_elements(left, left_scratch);
    sort_mv_elements(right, right_scratch);
    let mut left = left.iter_mut().peekable();
    let mut right = right.iter_mut().peekable();
    for output in scratch.iter_mut() {
        let next = match (left.peek(), right.peek()) {
            (Some(a), Some(b)) if CompareBinaryJSON(a, b) <= 0 => left.next(),
            (_, Some(_)) => right.next(),
            _ => left.next(),
        };
        *output = std::mem::take(next.expect("merge output matches the two input lengths"));
    }
    elems.swap_with_slice(scratch);
}

/// Compare scalar SQL datums or scan the source array for the indexed element.
pub fn compare_index_and_value(
    row_value: &SqlDatum,
    index_value: &SqlDatum,
    compare_multi_value_index: bool,
) -> Result<i32, ConsistencyError> {
    if compare_multi_value_index {
        return compare_mv_index_value(row_value, index_value, 0, None);
    }
    index_value
        .Compare(
            DefaultStmtNoWarningContext.clone(),
            row_value,
            &collate_dependency::derivedBinCollator,
        )
        .map_err(|error| ConsistencyError::DatumComparison(error.to_string()))
}
