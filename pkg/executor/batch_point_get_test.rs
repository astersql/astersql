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
// 批量点查模块中悲观锁缓存 Getter 的单元测试。
//
// 验证 `PessimisticLockCacheGetter::Get`：正常返回缓存值，
// 并在请求 `return_commit_ts` 时拒绝（该选项不被锁缓存路径支持）。

use crate::batch_point_get::{
    BatchPointGetExec, BatchPointGetIndexInfo, BatchPointGetRuntime, BatchPointGetTableInfo,
    PessimisticLockCacheGetter, PointGetKey, PointGetOptions, PointGetValue,
};
use astersql_util_chunk::Chunk;
use std::cmp::Ordering;
use std::collections::BTreeMap;

#[derive(Default)]
struct IndexRuntime {
    kv: BTreeMap<PointGetKey, PointGetValue>,
    batch_get_keys: Vec<Vec<PointGetKey>>,
}

impl BatchPointGetRuntime for IndexRuntime {
    type Context = ();
    type Handle = i64;
    type IndexValue = i64;
    type FieldType = ();
    type ColumnInfo = ();
    type RowDecoder = ();
    type Error = String;

    fn build_virtual_column_info(&self, _: &[()]) -> (Vec<usize>, Vec<()>) {
        (Vec::new(), Vec::new())
    }
    fn open_batch_getter(&mut self, _: bool, _: bool, _: i64) -> Result<(), String> {
        Ok(())
    }
    fn close_runtime_stats(
        &mut self,
        _: &BatchPointGetTableInfo,
        _: Option<&BatchPointGetIndexInfo>,
    ) {
    }
    fn reset_snapshot_runtime_stats(&mut self) {}
    fn maximum_execution_time_ms(&self) -> u64 {
        0
    }
    fn pessimistic_read_consistency(&self) -> bool {
        false
    }
    fn encode_unique_index_key(
        &self,
        _: &BatchPointGetTableInfo,
        _: &BatchPointGetIndexInfo,
        values: &[i64],
        _: i64,
    ) -> Result<Option<PointGetKey>, String> {
        Ok(Some(vec![values[0] as u8]))
    }
    fn batch_get(
        &mut self,
        _: &mut (),
        keys: &[PointGetKey],
        _: u64,
    ) -> Result<BTreeMap<PointGetKey, PointGetValue>, String> {
        self.batch_get_keys.push(keys.to_vec());
        Ok(keys
            .iter()
            .filter_map(|key| self.kv.get(key).map(|value| (key.clone(), value.clone())))
            .collect())
    }
    fn decode_index_handle(&self, value: &[u8]) -> Result<i64, String> {
        Ok(i64::from(value[0]))
    }
    fn global_index_partition_id(&self, value: &[u8]) -> Result<i64, String> {
        value
            .get(1)
            .copied()
            .map(i64::from)
            .ok_or_else(|| "missing global index partition ID".to_owned())
    }
    fn table_id_from_index_key(&self, _: &[u8]) -> i64 {
        42
    }
    fn partition_matches(&self, _: i64, names: &[String]) -> bool {
        names.is_empty()
    }
    fn compare_handles(&self, left: &i64, right: &i64, _: bool) -> Ordering {
        left.cmp(right)
    }
    fn encode_row_key(&self, id: i64, handle: &i64) -> PointGetKey {
        vec![id as u8, *handle as u8]
    }
    fn lock_keys(&mut self, _: &mut (), _: i64, _: &[PointGetKey]) -> Result<(), String> {
        Ok(())
    }
    fn weak_consistency(&self) -> bool {
        false
    }
    fn report_lookup_inconsistent(
        &mut self,
        _: &mut (),
        _: &BatchPointGetTableInfo,
        _: &BatchPointGetIndexInfo,
        _: &[u8],
        _: &[u8],
        _: &i64,
    ) -> Result<(), String> {
        Err("missing row for visible index entry".to_owned())
    }
    fn update_delta_for_table_id(&mut self, _: i64) {}
    fn reset_output_chunk(&self, _: &mut Chunk) {}
    fn output_chunk_is_full(&self, _: &Chunk) -> bool {
        false
    }
    fn decode_row(
        &mut self,
        handle: &i64,
        _: &[u8],
        output: &mut Chunk,
        _: &mut (),
    ) -> Result<(), String> {
        if output.NumCols() != 0 {
            output.AppendDatum(0, &astersql_types::datum::NewIntDatum(*handle));
        }
        Ok(())
    }
    fn fill_row_checksum(
        &mut self,
        _: usize,
        _: usize,
        _: &[PointGetValue],
        _: &[i64],
        _: &mut Chunk,
    ) -> Result<(), String> {
        Ok(())
    }
    fn fill_virtual_columns(
        &mut self,
        _: &[()],
        _: &[usize],
        _: &[()],
        _: &mut Chunk,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[test]
/// 命中缓存返回值；开启 return_commit_ts 时返回错误。
fn batch_point_get_lock_cache_returns_values_and_rejects_commit_ts_option() {
    let getter = PessimisticLockCacheGetter {
        values: BTreeMap::from([(b"k1".to_vec(), b"v1".to_vec())]),
    };
    assert_eq!(
        getter
            .Get(
                b"k1",
                PointGetOptions {
                    return_commit_ts: false
                }
            )
            .unwrap(),
        Some(b"v1".to_vec())
    );
    assert!(
        getter
            .Get(
                b"k1",
                PointGetOptions {
                    return_commit_ts: true
                }
            )
            .is_err()
    );
}

fn index_executor(global: bool) -> BatchPointGetExec<IndexRuntime> {
    BatchPointGetExec {
        masking: None,
        runtime: IndexRuntime::default(),
        table_info: BatchPointGetTableInfo {
            id: 1,
            partitioned: true,
            ignored_partition_ids: vec![42],
            ..Default::default()
        },
        index_info: Some(BatchPointGetIndexInfo {
            id: 2,
            global,
            primary: false,
        }),
        handles: Vec::new(),
        plan_physical_ids: Vec::new(),
        single_partition_id: 0,
        partition_names: Vec::new(),
        index_values: Vec::new(),
        lock: false,
        wait_time_ms: 0,
        initialized: false,
        values: Vec::new(),
        cursor: 0,
        row_decoder: (),
        keep_order: false,
        descending: false,
        columns: Vec::new(),
        virtual_column_indices: Vec::new(),
        virtual_column_field_types: Vec::new(),
    }
}

#[test]
fn batch_point_get_local_index_does_not_apply_global_partition_name_filter() {
    let mut executor = index_executor(false);
    executor.plan_physical_ids = vec![42];
    executor.partition_names = vec!["other_partition".to_owned()];
    executor.index_values = vec![vec![1]];
    executor.runtime.kv = BTreeMap::from([(vec![1], vec![7]), (vec![42, 7], b"value".to_vec())]);

    executor.initialize(&mut ()).unwrap();

    assert_eq!(executor.handles, vec![7]);
    assert_eq!(executor.values, vec![b"value".to_vec()]);
}

#[test]
fn test_initialize_commit_377c9e6() {
    let mut executor = index_executor(true);
    executor.index_values = vec![vec![1], vec![2]];
    executor.runtime.kv = BTreeMap::from([
        (vec![1], vec![7, 42]),
        (vec![2], vec![8, 43]),
        (vec![43, 8], b"visible row".to_vec()),
    ]);

    executor.initialize(&mut ()).unwrap();

    assert_eq!(
        executor.runtime.batch_get_keys,
        vec![vec![vec![1], vec![2]], vec![vec![43, 8]]]
    );
    assert_eq!(executor.plan_physical_ids, vec![43]);
    assert_eq!(executor.handles, vec![8]);
    assert_eq!(executor.values, vec![b"visible row".to_vec()]);
}

#[test]
fn batch_masks_decoded_rows_and_discards_raw_output_on_error() {
    let mut executor = index_executor(false);
    executor.initialized = true;
    executor.handles = vec![1, 2];
    executor.values = vec![vec![1], vec![2]];
    let mut plan = astersql_planner_core_operator_physicalop::BatchPointGetPlan::New(
        crate::physical_plan_runtime_test::context(),
    );
    let ty = astersql_parser_types::NewFieldType(astersql_parser_mysql::r#type::TypeLonglong);
    plan.PointGetPlan.Columns = vec![astersql_meta_model::ColumnInfo {
        FieldType: ty.clone(),
        ..Default::default()
    }];
    plan.PointGetPlan.MaskingExprs = vec![Some(Box::new(astersql_expression::NewInt64Const(42)))];
    executor.bind_masking(&plan);
    let mut output = astersql_util_chunk::NewChunkWithCapacity(vec![ty], 2);
    executor.Next(&mut (), &mut output).unwrap();
    assert_eq!(output.NumRows(), 2);
    for i in 0..2 {
        assert_eq!(output.GetRow(i).GetInt64(0), 42);
    }
    output.Reset();
    executor.cursor = 0;
    plan.PointGetPlan.MaskingExprs.push(None);
    executor.bind_masking(&plan);
    assert!(executor.Next(&mut (), &mut output).is_err());
    assert_eq!(output.NumRows(), 0);
}
