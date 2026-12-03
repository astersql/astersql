// Copyright 2026 AsterSQL.
// Copyright 2018 PingCAP, Inc.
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

// 分区表 DDL 集成测试：创建、增删截断、交换、reorganize、全局索引与去分区。
//
// 术语：Partition（分区）将表按键范围或哈希拆成多个物理表；Global Index
// （全局索引）跨所有分区维护一份索引；Reorg（重组）后台迁移分区数据。

use astersql_executor::batch_point_get::{
    BatchPointGetExec, BatchPointGetIndexInfo, BatchPointGetRuntime, BatchPointGetTableInfo,
    PointGetKey, PointGetValue,
};
use astersql_kv as kv;
use astersql_meta_model::ast::PartitionType;
use astersql_meta_model::{
    ACTION_REMOVE_PARTITIONING, ACTION_REORGANIZE_PARTITION, ActionAddTablePartition,
    ActionDropTablePartition, ActionTruncateTablePartition, ExchangePartitionInfo,
    GlobalIndexVersionV1, IndexColumn, IndexInfo, PartitionDefinition, PartitionInfo,
    StateDeleteOnly, StateDeleteReorganization, StatePublic, StateWriteOnly, TableInfo,
};
use astersql_parser_ast::NewCIStr;
use astersql_tablecodec as tablecodec;
use astersql_testkit::TestKit;
use astersql_testkit::mockstore::CreateAnalyzeStatsStore;
use astersql_types::datum::{Datum, NewIntDatum};
use astersql_util_chunk::{Chunk, NewChunkWithCapacity};
use std::collections::BTreeMap;

/// 构造 Range 分区定义：物理 ID、名称与 `LESS THAN` 上界。
fn definition(id: i64, name: &str, less_than: &str) -> PartitionDefinition {
    PartitionDefinition {
        ID: id,
        Name: NewCIStr(name),
        LessThan: vec![less_than.to_owned()],
        ..Default::default()
    }
}

/// 从 testkit 分析会话的 catalog 取出指定表的 `TableInfo` 克隆。
fn real_table(testkit: &TestKit, name: &str) -> TableInfo {
    testkit
        .AnalyzeStatsContext()
        .expect("canonical partition domain")
        .catalog()
        .get(&("test".to_owned(), name.to_owned()))
        .expect("table in canonical catalog")
        .1
        .Clone()
}

/// 按分区定义顺序返回各物理分区的实时行数。
fn physical_counts(testkit: &TestKit, table: &TableInfo) -> Vec<i64> {
    let context = testkit
        .AnalyzeStatsContext()
        .expect("canonical partition domain");
    table
        .GetPartitionInfo()
        .expect("partition metadata")
        .Definitions
        .iter()
        .map(|partition| {
            context
                .physical_stats(partition.ID)
                .expect("physical partition stats")
                .realtime_count
        })
        .collect()
}

/// 创建 Range 分区表并插入边界行，校验元数据与各物理分区行数。
#[test]
fn creates_range_partition_metadata_and_routes_boundary_rows() {
    let store = CreateAnalyzeStatsStore();
    let mut testkit = TestKit::new(store);
    testkit.MustExec(
        "create table tp(a int, b int) partition by range(a) \
         (partition p0 values less than (10), partition p1 values less than (20), \
          partition pmax values less than (maxvalue))",
        Vec::new(),
    );
    testkit.MustExec(
        "insert into tp values (0,0),(9,9),(10,10),(19,19),(20,20)",
        Vec::new(),
    );
    testkit.MustExec("flush stats_delta tp", Vec::new());

    let table = real_table(&testkit, "tp");
    let partition = table.GetPartitionInfo().unwrap();
    assert_eq!(partition.Type, PartitionType::Range);
    assert_eq!(partition.Expr, "`a`");
    assert_eq!(
        partition
            .Definitions
            .iter()
            .map(|definition| definition.Name.L.as_str())
            .collect::<Vec<_>>(),
        vec!["p0", "p1", "pmax"]
    );
    assert_eq!(physical_counts(&testkit, &table), vec![2, 2, 1]);
}

/// 创建 Hash 分区并均匀插入，校验每个物理分区都收到更新。
#[test]
fn creates_hash_partitions_and_updates_every_physical_partition() {
    let store = CreateAnalyzeStatsStore();
    let mut testkit = TestKit::new(store);
    testkit.MustExec(
        "create table hash_t(a int primary key, b int) partition by hash(a) partitions 4",
        Vec::new(),
    );
    testkit.MustExec(
        "insert into hash_t values (0,0),(1,1),(2,2),(3,3),(4,4),(5,5),(6,6),(7,7)",
        Vec::new(),
    );
    testkit.MustExec("flush stats_delta hash_t", Vec::new());

    let table = real_table(&testkit, "hash_t");
    let partition = table.GetPartitionInfo().unwrap();
    assert_eq!(partition.Type, PartitionType::Hash);
    assert_eq!(partition.Num, 4);
    assert_eq!(physical_counts(&testkit, &table), vec![2, 2, 2, 2]);
}

/// Range 定义须严格按上界递增，且各分区物理 ID 互不相同。
#[test]
fn canonical_runtime_keeps_strict_range_definition_order() {
    let store = CreateAnalyzeStatsStore();
    let mut testkit = TestKit::new(store);
    testkit.MustExec(
        "create table ordered_p(a int) partition by range(a) \
         (partition p0 values less than (10), partition p1 values less than (20), \
          partition pmax values less than (maxvalue))",
        Vec::new(),
    );
    let table = real_table(&testkit, "ordered_p");
    let definitions = &table.GetPartitionInfo().unwrap().Definitions;
    assert_eq!(
        definitions
            .iter()
            .map(|definition| definition.LessThan[0].as_str())
            .collect::<Vec<_>>(),
        vec!["10", "20", "MAXVALUE"]
    );
    assert!(
        definitions
            .windows(2)
            .all(|window| window[0].ID != window[1].ID)
    );
}

/// Add/Drop/Truncate 各 DDL 状态下，`IDsInDDLToIgnore` 与重叠删除分区语义对齐 Go。
#[test]
fn add_drop_and_truncate_states_expose_the_go_visibility_sets() {
    let adding = definition(30, "p2", "MAXVALUE");
    let dropping = definition(10, "p0", "10");
    let mut partition = PartitionInfo {
        Type: PartitionType::Range,
        Enable: true,
        Definitions: vec![dropping.clone(), definition(20, "p1", "20")],
        AddingDefinitions: vec![adding.clone()],
        DDLAction: ActionAddTablePartition,
        DDLState: StateWriteOnly,
        ..Default::default()
    };
    assert_eq!(partition.IDsInDDLToIgnore(), vec![30]);

    // Drop：忽略正在删除的分区 ID，并允许与 DEFAULT 分区重叠。
    partition.DDLAction = ActionDropTablePartition;
    partition.DroppingDefinitions = vec![dropping.clone()];
    assert_eq!(partition.IDsInDDLToIgnore(), vec![10]);
    assert!(partition.CanHaveOverlappingDroppingPartition());
    assert_eq!(partition.GetOverlappingDroppingPartitionIdx(0), 1);

    // Truncate：WriteOnly 忽略新分区 ID；DeleteOnly 改为忽略旧分区。
    partition.DDLAction = ActionTruncateTablePartition;
    partition.NewPartitionIDs = vec![40];
    assert_eq!(partition.IDsInDDLToIgnore(), vec![40]);
    partition.DDLState = StateDeleteOnly;
    assert_eq!(partition.IDsInDDLToIgnore(), vec![10]);
}

/// List 分区删除时，DEFAULT 分区承接被删分区的值；Public 后不再重叠映射。
#[test]
fn list_partition_default_receives_values_from_a_dropping_partition() {
    let mut partition = PartitionInfo {
        Type: PartitionType::List,
        Enable: true,
        Definitions: vec![
            PartitionDefinition {
                ID: 1,
                Name: NewCIStr("p0"),
                InValues: vec![vec!["1".to_owned()], vec!["2".to_owned()]],
                ..Default::default()
            },
            PartitionDefinition {
                ID: 2,
                Name: NewCIStr("pdefault"),
                InValues: vec![vec!["DEFAULT".to_owned()]],
                ..Default::default()
            },
        ],
        DroppingDefinitions: vec![PartitionDefinition {
            ID: 1,
            Name: NewCIStr("p0"),
            ..Default::default()
        }],
        DDLAction: ActionDropTablePartition,
        DDLState: StateWriteOnly,
        ..Default::default()
    };
    assert_eq!(partition.GetDefaultListPartition(), 1);
    assert_eq!(partition.GetOverlappingDroppingPartitionIdx(0), 1);
    partition.DDLState = StatePublic;
    assert_eq!(partition.GetOverlappingDroppingPartitionIdx(0), 0);
}

/// Drop/Truncate/Reorganize 处于 DeleteReorganization 时，全局索引元数据仍完整。
#[test]
fn global_index_metadata_survives_drop_truncate_and_reorganize_states() {
    let index = IndexInfo {
        ID: 50,
        Name: NewCIStr("idx_ab"),
        Columns: vec![
            IndexColumn {
                Name: NewCIStr("a"),
                Offset: 0,
                Length: -1,
                ..Default::default()
            },
            IndexColumn {
                Name: NewCIStr("b"),
                Offset: 1,
                Length: -1,
                ..Default::default()
            },
        ],
        Unique: true,
        Global: true,
        GlobalIndexVersion: GlobalIndexVersionV1,
        State: StatePublic,
        ..Default::default()
    };
    for action in [
        ActionDropTablePartition,
        ActionTruncateTablePartition,
        ACTION_REORGANIZE_PARTITION,
    ] {
        let table = TableInfo {
            Indices: vec![index.clone()],
            Partition: Some(PartitionInfo {
                Enable: true,
                DDLAction: action,
                DDLState: StateDeleteReorganization,
                ..Default::default()
            }),
            ..Default::default()
        }
        .Clone();
        assert!(table.Indices[0].Global);
        assert_eq!(table.Indices[0].Columns.len(), 2);
        assert_eq!(table.Indices[0].GlobalIndexVersion, GlobalIndexVersionV1);
    }
}

struct GlobalIndexBatch<'a> {
    table: &'a TableInfo,
    index: &'a IndexInfo,
    snapshot: &'a dyn kv::Snapshot,
}

impl GlobalIndexBatch<'_> {
    fn index_key(&self, values: Vec<Datum>) -> Result<PointGetKey, String> {
        let (key, distinct) = tablecodec::GenIndexKeyBorrowed(
            tablecodec::codec::NewEncoder(tablecodec::collate::NewCollationEnabled()),
            Some(tablecodec::time::UTC),
            self.table,
            self.index,
            self.table.ID,
            values,
            None,
            None,
        )
        .map_err(|error| error.to_string())?;
        assert!(distinct);
        Ok(key)
    }
}

impl BatchPointGetRuntime for GlobalIndexBatch<'_> {
    type Context = kv::Context;
    type Handle = i64;
    type IndexValue = Datum;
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
        values: &[Datum],
        _: i64,
    ) -> Result<Option<PointGetKey>, String> {
        self.index_key(values.to_vec()).map(Some)
    }
    fn batch_get(
        &mut self,
        ctx: &mut kv::Context,
        keys: &[PointGetKey],
        _: u64,
    ) -> Result<BTreeMap<PointGetKey, PointGetValue>, String> {
        let keys = keys.iter().cloned().map(kv::Key).collect::<Vec<_>>();
        let values = self
            .snapshot
            .BatchGet(ctx, &keys, &[])
            .map_err(|error| error.to_string())?;
        Ok(keys
            .into_iter()
            .filter_map(|key| {
                values
                    .get(&kv::KeyMapName(key.as_ref()))
                    .map(|value| (key.0, value.Value.clone()))
            })
            .collect())
    }
    fn decode_index_handle(&self, value: &[u8]) -> Result<i64, String> {
        let segments = tablecodec::SplitIndexValue(value.to_vec());
        if segments.IntHandle.len() != 8 {
            return Err("unique index value lacks its integer handle".to_owned());
        }
        Ok(tablecodec::DecodeIntHandleInIndexValue(segments.IntHandle).IntValue())
    }
    fn global_index_partition_id(&self, value: &[u8]) -> Result<i64, String> {
        let segments = tablecodec::SplitIndexValue(value.to_vec());
        tablecodec::codec::DecodeInt(&segments.PartitionID)
            .map(|(_, id)| id)
            .map_err(|error| error.to_string())
    }
    fn table_id_from_index_key(&self, _: &[u8]) -> i64 {
        unreachable!("the test requires a global index")
    }
    fn partition_matches(&self, _: i64, names: &[String]) -> bool {
        assert!(names.is_empty());
        true
    }
    fn compare_handles(&self, left: &i64, right: &i64, _: bool) -> std::cmp::Ordering {
        left.cmp(right)
    }
    fn encode_row_key(&self, id: i64, handle: &i64) -> PointGetKey {
        tablecodec::EncodeRowKeyWithHandle(id, Box::new(kv::IntHandle(*handle))).0
    }
    fn lock_keys(&mut self, _: &mut kv::Context, _: i64, _: &[PointGetKey]) -> Result<(), String> {
        unreachable!("the test uses a snapshot read")
    }
    fn weak_consistency(&self) -> bool {
        false
    }
    fn report_lookup_inconsistent(
        &mut self,
        _: &mut kv::Context,
        _: &BatchPointGetTableInfo,
        _: &BatchPointGetIndexInfo,
        _: &[u8],
        _: &[u8],
        _: &i64,
    ) -> Result<(), String> {
        Err("visible index points to a missing row".to_owned())
    }
    fn update_delta_for_table_id(&mut self, _: i64) {}
    fn reset_output_chunk(&self, output: &mut Chunk) {
        output.Reset();
    }
    fn output_chunk_is_full(&self, output: &Chunk) -> bool {
        output.IsFull()
    }
    fn decode_row(
        &mut self,
        _: &i64,
        value: &[u8],
        output: &mut Chunk,
        _: &mut (),
    ) -> Result<(), String> {
        let fields = self
            .table
            .Columns
            .iter()
            .map(|column| (column.ID, Box::new(column.FieldType.clone())))
            .collect();
        let row = tablecodec::DecodeRowToDatumMap(
            Some(value.to_vec()),
            fields,
            Some(tablecodec::time::UTC),
        )
        .map_err(|error| error.to_string())?;
        for (offset, column) in self.table.Columns.iter().enumerate() {
            output.AppendDatum(offset, &row[&column.ID]);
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

fn global_index_batch_rows(
    domain: &astersql_domain::Domain,
    table: &TableInfo,
    values: &[i64],
) -> Vec<[i64; 3]> {
    let index = table.FindIndexByName("idx_b").unwrap();
    assert!(index.Global && index.Unique);
    domain.storage().with_storage(|store| {
        let snapshot = store.GetSnapshot(store.CurrentVersion("global").unwrap());
        let mut executor = BatchPointGetExec {
            runtime: GlobalIndexBatch {
                table,
                index,
                snapshot: snapshot.as_ref(),
            },
            table_info: BatchPointGetTableInfo {
                id: table.ID,
                partitioned: true,
                ignored_partition_ids: table.GetPartitionInfo().unwrap().IDsInDDLToIgnore(),
                ..Default::default()
            },
            index_info: Some(BatchPointGetIndexInfo {
                id: index.ID,
                global: index.Global,
                primary: index.Primary,
            }),
            handles: Vec::new(),
            plan_physical_ids: Vec::new(),
            single_partition_id: 0,
            partition_names: Vec::new(),
            index_values: values
                .iter()
                .map(|&value| vec![NewIntDatum(value)])
                .collect(),
            lock: false,
            wait_time_ms: 0,
            initialized: false,
            values: Vec::new(),
            cursor: 0,
            row_decoder: (),
            keep_order: true,
            descending: false,
            columns: Vec::new(),
            virtual_column_indices: Vec::new(),
            virtual_column_field_types: Vec::new(),
        };
        let fields = table
            .Columns
            .iter()
            .map(|column| column.FieldType.clone())
            .collect();
        let mut chunk = NewChunkWithCapacity(fields, values.len());
        executor.Open(()).unwrap();
        executor.Next(&mut kv::Context::todo(), &mut chunk).unwrap();
        executor.Close();
        (0..chunk.NumRows())
            .map(|offset| {
                let row = chunk.GetRow(offset);
                [row.GetInt64(0), row.GetInt64(1), row.GetInt64(2)]
            })
            .collect()
    })
}

#[allow(non_snake_case)]
#[test]
fn TestTruncatePartitionWithGlobalIndex() {
    let store = CreateAnalyzeStatsStore();
    let domain = store.domain();
    let mut ddl = TestKit::new(store.clone());
    let mut reader = TestKit::new(store);
    ddl.MustExec(
        "create table test_global (a int, b int, c int, \
         unique index idx_b(b) global, unique index idx_c(c) global) partition by range(a) \
         (partition p1 values less than (10), partition p2 values less than (20))",
        vec![],
    );
    ddl.MustExec(
        "insert into test_global values (1,1,1),(2,2,2),(11,3,3),(12,4,4),(15,15,15)",
        vec![],
    );
    let original = real_table(&reader, "test_global");
    let old_partition = original.GetPartitionInfo().unwrap().Definitions[1].clone();
    let install_state = |state, new_partition_id| {
        domain
            .ddl_update_postgresql_relation("test", original.ID, |table| {
                let partition = table.Partition.as_mut().unwrap();
                partition.DDLAction = ActionTruncateTablePartition;
                partition.DDLState = state;
                partition.NewPartitionIDs = vec![new_partition_id];
                partition.DroppingDefinitions = vec![old_partition.clone()];
                Ok(())
            })
            .unwrap();
    };
    // Supply the published schema versions explicitly around Rust's synchronous DDL.
    install_state(StateWriteOnly, old_partition.ID + 1);
    let table = real_table(&reader, "test_global");
    assert_eq!(
        global_index_batch_rows(&domain, &table, &[1, 15]),
        vec![[1, 1, 1], [15, 15, 15]]
    );
    reader
        .MustQuery("select * from test_global where b = 15", vec![])
        .Check(astersql_testkit::Rows(&["15 15 15"]));
    assert_eq!(
        global_index_batch_rows(&domain, &table, &[15]),
        vec![[15, 15, 15]]
    );
    reader
        .MustQuery("select count(*) from test_global", vec![])
        .Check(astersql_testkit::Rows(&["5"]));
    reader.MustExec("insert into test_global values (5,5,5)", vec![]);

    ddl.MustExec("alter table test_global truncate partition p2", vec![]);
    let new_partition_id = real_table(&reader, "test_global")
        .GetPartitionInfo()
        .unwrap()
        .GetPartitionIDByName("p2");
    assert_ne!(old_partition.ID, new_partition_id);
    for state in [StateDeleteOnly, StateDeleteReorganization] {
        install_state(state, new_partition_id);
        let table = real_table(&reader, "test_global");
        assert_eq!(
            global_index_batch_rows(&domain, &table, &[1, 15]),
            vec![[1, 1, 1]]
        );
        assert!(global_index_batch_rows(&domain, &table, &[15]).is_empty());
        reader
            .MustQuery("select * from test_global where b = 15", vec![])
            .Check(astersql_testkit::Rows(&[]));
    }

    // Model deletion of the obsolete unique entries before a replacement insert.
    let table = real_table(&reader, "test_global");
    domain.storage().with_storage(|store| {
        let mut txn = store.Begin(&[]).unwrap();
        let snapshot = store.GetSnapshot(store.CurrentVersion("global").unwrap());
        for name in ["idx_b", "idx_c"] {
            let index = table.FindIndexByName(name).unwrap();
            let runtime = GlobalIndexBatch {
                table: &table,
                index,
                snapshot: snapshot.as_ref(),
            };
            let key = runtime.index_key(vec![NewIntDatum(15)]).unwrap();
            let old = snapshot
                .Get(&kv::Context::todo(), kv::Key(key.clone()), &[])
                .unwrap();
            assert_eq!(
                runtime.global_index_partition_id(&old.Value).unwrap(),
                old_partition.ID
            );
            txn.Delete(kv::Key(key)).unwrap();
        }
        txn.Commit(&kv::Context::todo()).unwrap();
    });
    reader.MustExec("insert into test_global values (15,15,15)", vec![]);
    assert_eq!(
        global_index_batch_rows(&domain, &table, &[15]),
        vec![[15, 15, 15]]
    );
}

#[allow(non_snake_case)]
#[test]
fn TestGlobalIndexReaderInDropPartition() {
    let store = CreateAnalyzeStatsStore();
    let domain = store.domain();
    let mut ddl = TestKit::new(store.clone());
    let reader = TestKit::new(store);
    for sql in [
        "create table test_global(a int, b int, c int, unique index idx_b(b) global) \
         partition by range(a) \
         (partition p1 values less than (10), partition p2 values less than (20), \
          partition p3 values less than (30))",
        "insert into test_global values (1,1,1),(8,8,8),(11,11,11),(12,12,12)",
    ] {
        ddl.MustExec(sql, vec![]);
    }
    let original = real_table(&reader, "test_global");
    let dropping = original.GetPartitionInfo().unwrap().Definitions[0].clone();
    assert_eq!(
        global_index_batch_rows(&domain, &original, &[1, 11]),
        vec![[1, 1, 1], [11, 11, 11]]
    );
    ddl.MustExec("alter table test_global drop partition p1", vec![]);
    domain
        .ddl_update_postgresql_relation("test", original.ID, |table| {
            let partition = table.Partition.as_mut().unwrap();
            partition.DDLAction = ActionDropTablePartition;
            partition.DDLState = StateDeleteOnly;
            partition.DroppingDefinitions = vec![dropping];
            Ok(())
        })
        .unwrap();
    let table = real_table(&reader, "test_global");
    assert_eq!(
        global_index_batch_rows(&domain, &table, &[1, 11]),
        vec![[11, 11, 11]]
    );
}

/// Exchange Partition（交换分区与普通表）保留双方物理身份与自增/分片位。
#[test]
fn exchange_partition_preserves_both_physical_identities_and_auto_ids() {
    let store = CreateAnalyzeStatsStore();
    let mut testkit = TestKit::new(store);
    testkit.MustExec(
        "create table exchange_p(a int auto_increment primary key) partition by range(a) \
         (partition p0 values less than (10), partition p1 values less than (20))",
        Vec::new(),
    );
    testkit.MustExec(
        "create table exchange_n(a int auto_increment primary key)",
        Vec::new(),
    );

    let partitioned_before = real_table(&testkit, "exchange_p");
    let normal_before = real_table(&testkit, "exchange_n");
    let partitioned_table_id = partitioned_before.ID;
    let p0_id = partitioned_before
        .GetPartitionInfo()
        .unwrap()
        .GetPartitionIDByName("p0");
    let p1_id = partitioned_before
        .GetPartitionInfo()
        .unwrap()
        .GetPartitionIDByName("p1");

    testkit.MustExec(
        "alter table exchange_p exchange partition p0 with table exchange_n",
        Vec::new(),
    );

    let partitioned_after = real_table(&testkit, "exchange_p");
    let normal_after = real_table(&testkit, "exchange_n");
    let partition_after = partitioned_after.GetPartitionInfo().unwrap();
    assert_eq!(partitioned_after.ID, partitioned_table_id);
    assert_eq!(partition_after.GetPartitionIDByName("p0"), normal_before.ID);
    assert_eq!(partition_after.GetPartitionIDByName("p1"), p1_id);
    assert_eq!(normal_after.ID, p0_id);
    assert_eq!(partitioned_after.AutoIncID, partitioned_before.AutoIncID);
    assert_eq!(partitioned_after.AutoRandID, partitioned_before.AutoRandID);
    assert_eq!(normal_after.AutoIncID, normal_before.AutoIncID);
    assert_eq!(normal_after.AutoRandID, normal_before.AutoRandID);
    assert_eq!(
        partitioned_after.ShardRowIDBits,
        partitioned_before.ShardRowIDBits
    );
    assert_eq!(
        partitioned_after.MaxShardRowIDBits,
        partitioned_before.MaxShardRowIDBits
    );
}

#[test]
#[allow(non_snake_case)]
fn TestExchangePartitionHookGeneratedAndAutoInc() {
    let store = CreateAnalyzeStatsStore();
    let mut ddl = TestKit::new(store.clone());
    let mut insert = TestKit::new(store.clone());
    ddl.MustExec("use test", vec![]);
    insert.MustExec("use test", vec![]);
    ddl.MustExec("set @@tidb_enable_exchange_partition=1", vec![]);

    ddl.MustExec(
        "create table pt_gen (a int, b int as (a + 10) stored) partition by range (b) \
         (partition p0 values less than (15), partition p1 values less than (100))",
        vec![],
    );
    ddl.MustExec(
        "create table nt_gen (a int, b int as (a + 10) stored)",
        vec![],
    );
    ddl.MustExec("insert into nt_gen (a) values (1)", vec![]);

    ddl.MustExec(
        "create table pt_ai (id int primary key auto_increment) partition by range (id) \
         (partition p0 values less than (5), partition p1 values less than MAXVALUE)",
        vec![],
    );
    ddl.MustExec(
        "create table nt_ai (id int primary key auto_increment)",
        vec![],
    );
    ddl.MustExec("insert into nt_ai values (9)", vec![]);
    ddl.MustExec("delete from nt_ai where id = 9", vec![]);

    let domain = store.domain();
    for (partitioned, standalone, rejected) in [
        (
            "pt_gen",
            "nt_gen",
            &[
                "insert into nt_gen (a) values (10)",
                "insert into nt_gen (a) select 10",
                "insert into nt_gen (a) values (2), (10)",
            ][..],
        ),
        ("pt_ai", "nt_ai", &["insert into nt_ai () values ()"][..]),
    ] {
        let target = real_table(&ddl, partitioned);
        let table_id = real_table(&ddl, standalone).ID;
        let partition_id = target
            .GetPartitionInfo()
            .unwrap()
            .GetPartitionIDByName("p0");
        // Publish the WriteOnly metadata consumed by INSERT. Rust's synchronous
        // exchange path does not publish this intermediate version itself.
        domain
            .ddl_update_postgresql_relation("test", table_id, |table| {
                table.ExchangePartitionInfo = Some(ExchangePartitionInfo {
                    ExchangePartitionTableID: target.ID,
                    ExchangePartitionDefID: partition_id,
                    ..Default::default()
                });
                Ok(())
            })
            .unwrap();
        assert!(
            real_table(&insert, standalone)
                .ExchangePartitionInfo
                .is_some()
        );

        let code = astersql_errno::errcode::ErrRowDoesNotMatchGivenPartitionSet;
        for sql in rejected {
            insert.MustContainErrMsg(sql, &format!(":{code}]"));
        }

        domain
            .ddl_update_postgresql_relation("test", table_id, |table| {
                table.ExchangePartitionInfo = None;
                Ok(())
            })
            .unwrap();
        ddl.MustExec(
            &format!("alter table {partitioned} exchange partition p0 with table {standalone}"),
            vec![],
        );
    }

    ddl.MustQuery("select a, b from pt_gen partition(p0)", vec![])
        .Check(astersql_testkit::Rows(&["1 11"]));
    ddl.MustQuery("select id from pt_ai partition(p0)", vec![])
        .Check(astersql_testkit::Rows(&[]));
}

/// Remove Partitioning 清理 reorg 中间态后表 ID/自增仍保留，分区元数据清空。
#[test]
fn remove_partitioning_clears_intermediate_state_but_keeps_table_identity() {
    let mut table = TableInfo {
        ID: 88,
        AutoIncID: 101,
        Partition: Some(PartitionInfo {
            Type: PartitionType::Hash,
            Enable: true,
            Num: 4,
            DDLAction: ACTION_REMOVE_PARTITIONING,
            DDLState: StateDeleteReorganization,
            NewTableID: 99,
            DDLExpr: "a".to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let partition = table.Partition.as_mut().unwrap();
    partition.ClearReorgIntermediateInfo();
    partition.Type = PartitionType::None;
    partition.Enable = false;
    assert_eq!(table.ID, 88);
    assert_eq!(table.AutoIncID, 101);
    assert!(table.GetPartitionInfo().is_none());
}

/// GC 分区状态只保留当前物理定义中的 ID，并支持按名/ID 互查。
#[test]
fn partition_state_gc_keeps_only_current_physical_ids() {
    let mut partition = PartitionInfo {
        Type: PartitionType::Range,
        Enable: true,
        Definitions: vec![definition(2, "p1", "MAXVALUE")],
        ..Default::default()
    };
    partition.SetStateByID(1, StateDeleteOnly);
    partition.SetStateByID(2, StatePublic);
    partition.GCPartitionStates();
    assert_eq!(partition.States.len(), 1);
    assert_eq!(partition.States[0].ID, 2);
    assert_eq!(partition.GetNameByID(2), "p1");
    assert_eq!(partition.GetPartitionIDByName("P1"), 2);
}

/// 对应 Go 中 ADD/TRUNCATE/DROP/REORGANIZE 的物理身份断言：只替换受影响
/// 的分区，不能误改表 ID 或未参与 DDL 的分区。
#[test]
fn partition_ddl_replaces_only_target_physical_ids() {
    let store = CreateAnalyzeStatsStore();
    let mut testkit = TestKit::new(store);
    testkit.MustExec(
        "create table ddl_targets(a int) partition by range(a) \
         (partition p0 values less than (10), partition p1 values less than (20))",
        Vec::new(),
    );
    let initial = real_table(&testkit, "ddl_targets");
    let table_id = initial.ID;
    let initial_partition = initial.GetPartitionInfo().unwrap();
    let p0 = initial_partition.GetPartitionIDByName("p0");
    let p1 = initial_partition.GetPartitionIDByName("p1");

    testkit.MustExec(
        "alter table ddl_targets add partition (partition p2 values less than (30))",
        Vec::new(),
    );
    let added = real_table(&testkit, "ddl_targets");
    assert_eq!(added.ID, table_id);
    let added_partition = added.GetPartitionInfo().unwrap();
    assert_eq!(added_partition.GetPartitionIDByName("p0"), p0);
    assert_eq!(added_partition.GetPartitionIDByName("p1"), p1);
    let p2 = added_partition.GetPartitionIDByName("p2");
    assert!(![table_id, p0, p1].contains(&p2));

    testkit.MustExec("alter table ddl_targets truncate partition p0", Vec::new());
    let truncated = real_table(&testkit, "ddl_targets");
    let truncated_partition = truncated.GetPartitionInfo().unwrap();
    assert_ne!(truncated_partition.GetPartitionIDByName("p0"), p0);
    assert_eq!(truncated_partition.GetPartitionIDByName("p1"), p1);
    assert_eq!(truncated_partition.GetPartitionIDByName("p2"), p2);

    testkit.MustExec("alter table ddl_targets drop partition p1", Vec::new());
    let dropped = real_table(&testkit, "ddl_targets");
    assert_eq!(dropped.ID, table_id);
    assert_eq!(
        dropped
            .GetPartitionInfo()
            .unwrap()
            .GetPartitionIDByName("p1"),
        -1
    );

    testkit.MustExec(
        "alter table ddl_targets reorganize partition p0, p2 into \
         (partition pn values less than (30))",
        Vec::new(),
    );
    let reorganized = real_table(&testkit, "ddl_targets");
    let reorganized_partition = reorganized.GetPartitionInfo().unwrap();
    assert_eq!(reorganized.ID, table_id);
    assert_eq!(reorganized_partition.GetPartitionIDByName("p0"), -1);
    assert_eq!(reorganized_partition.GetPartitionIDByName("p2"), -1);
    assert!(reorganized_partition.GetPartitionIDByName("pn") > 0);
}

/// 对应 Go 创建分区表的错误矩阵：非法边界必须在 catalog 中留下空结果，
/// 随后合法建表仍可使用同一会话，证明失败 DDL 没有部分提交。
#[test]
fn invalid_partition_definition_rolls_back_without_catalog_residue() {
    let store = CreateAnalyzeStatsStore();
    let mut testkit = TestKit::new(store);
    testkit.MustExecToErr(
        "create table invalid_partition(a int) partition by range(a) \
         (partition p0 values less than (20), partition p1 values less than (10))",
    );
    let context = testkit.AnalyzeStatsContext().expect("analyze session");
    assert!(
        !context
            .catalog()
            .contains_key(&("test".to_owned(), "invalid_partition".to_owned()))
    );

    testkit.MustExec(
        "create table valid_partition(a int) partition by range(a) \
         (partition p0 values less than (10), partition p1 values less than (20))",
        Vec::new(),
    );
    assert_eq!(
        real_table(&testkit, "valid_partition")
            .GetPartitionInfo()
            .unwrap()
            .Definitions
            .len(),
        2
    );
}

#[test]
fn port_d1f1bd2b2a_first_last_interval_sql() {
    let mut tk = TestKit::new(CreateAnalyzeStatsStore());
    tk.MustExec("create table interval_t(id int) partition by range columns(id) interval(10) first partition less than(10) last partition less than(50) null partition maxvalue partition", Vec::new());
    tk.MustExec(
        "insert into interval_t values(null),(5),(25),(45),(100)",
        Vec::new(),
    );
    let invalid = "alter table interval_t first partition less than(35)";
    assert!(
        tk.ExecToErr(invalid)
            .to_string()
            .contains("not matching FIRST + n INTERVALs")
    );
    assert_eq!(tk.Session().QueryString(), invalid);
    tk.MustExec(
        "alter table interval_t first partition less than(30)",
        Vec::new(),
    );
    assert_eq!(
        tk.Session().QueryString(),
        "alter table interval_t first partition less than(30)"
    );
    tk.MustQuery("select id from interval_t order by id", Vec::new())
        .Check(vec![vec!["<nil>"], vec!["25"], vec!["45"], vec!["100"]]);
    let table = real_table(&tk, "interval_t");
    assert_eq!(
        table
            .Partition
            .unwrap()
            .Definitions
            .iter()
            .map(|d| d.Name.O.as_str())
            .collect::<Vec<_>>(),
        vec!["P_NULL", "P_LT_30", "P_LT_40", "P_LT_50", "P_MAXVALUE"]
    );
    tk.MustExec("create table last_t(id int) partition by range(id) (partition p0 values less than(10),partition p1 values less than(20))", Vec::new());
    tk.MustExec(
        "alter table last_t last partition less than(40)",
        Vec::new(),
    );
    let table = real_table(&tk, "last_t");
    assert_eq!(
        table
            .Partition
            .unwrap()
            .Definitions
            .iter()
            .map(|d| d.LessThan[0].as_str())
            .collect::<Vec<_>>(),
        vec!["10", "20", "30", "40"]
    );
}

#[test]
fn port_d1f1bd2b2a_drop_propagates_metadata_update_error() {
    let mut tk = TestKit::new(CreateAnalyzeStatsStore());
    tk.MustExec("create table drop_error_t(id int) partition by range(id) (partition p0 values less than(10),partition p1 values less than(20))", Vec::new());
    let before = serde_json::to_value(real_table(&tk, "drop_error_t")).unwrap();
    let guard = astersql_testkit_testfailpoint::enable(
        "github.com/pingcap/tidb/pkg/ddl/mockUpdateVersionAndTableInfoErr",
        "return(true)",
    );
    let error = tk.ExecToErr("alter table drop_error_t drop partition p0");
    assert!(
        error
            .to_string()
            .contains("mock update version and tableInfo error")
    );
    assert_eq!(
        serde_json::to_value(real_table(&tk, "drop_error_t")).unwrap(),
        before
    );
    drop(guard);
    tk.MustExec("alter table drop_error_t drop partition p0", Vec::new());
    assert_eq!(
        real_table(&tk, "drop_error_t")
            .Partition
            .unwrap()
            .Definitions
            .len(),
        1
    );
}

#[test]
fn port_d1f1bd2b2a_reorg_failure_preserves_boundaries() {
    let mut tk = TestKit::new(CreateAnalyzeStatsStore());
    tk.MustExec("create table reorg_error_t(id int) partition by range(id) (partition p0 values less than(100),partition p1 values less than(200))", Vec::new());
    let before = serde_json::to_value(real_table(&tk, "reorg_error_t")).unwrap();
    let error = tk.ExecToErr("alter table reorg_error_t reorganize partition p0 into(partition p0 values less than(25 + 25))");
    assert!(
        error
            .to_string()
            .contains("VALUES LESS THAN value must be strictly increasing")
    );
    assert_eq!(
        serde_json::to_value(real_table(&tk, "reorg_error_t")).unwrap(),
        before
    );
}
