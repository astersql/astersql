// Copyright 2026 AsterSQL.
// Copyright 2025 PingCAP, Inc.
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

// 亲和性（Affinity）功能的单元测试。
//
// 亲和性用于把表或分区的数据（按 key 范围划分的 Region，Region 是
// 分布式存储层中一段连续 key 空间的数据分片）绑定到同一批亲和组
// （Affinity Group），由 PD（Placement Driver，集群调度中枢）负责把
// 组内 Region 调度到相近的存储节点，从而提升局部性。
//
// 本文件通过内存实现的编解码器与组管理器，验证以下逻辑：
// - 按表级 / 分区级亲和性构建亲和组定义（组 ID 与 key 范围）；
// - 创建 / 删除亲和组的幂等性与部分删除；
// - 删库时对多张表的亲和组做批量删除。

use std::collections::BTreeMap;

use crate::affinity::{
    AffinityCodec, AffinityError, AffinityGroupKeyRange, AffinityGroupManager, AffinityLevel,
    AffinityTable, batch_delete_table_affinity_groups, build_affinity_group_definitions,
    create_table_affinity_groups, delete_table_affinity_groups, get_partition_affinity_group_id,
    get_table_affinity_group_id,
};

/// 测试用的简单编解码器：给原始 key 范围统一加上 `k:` 前缀，
/// 模拟真实场景中把表内 key 编码为存储层 Region key 的过程。
struct PrefixCodec;

impl AffinityCodec for PrefixCodec {
    /// 把逻辑上的起止 key 编码为带 `k:` 前缀的 Region key 范围。
    fn encode_region_range(&self, start: Vec<u8>, end: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
        (
            [b"k:".as_slice(), start.as_slice()].concat(),
            [b"k:".as_slice(), end.as_slice()].concat(),
        )
    }
}

struct KeyspaceCodec(u32);

impl AffinityCodec for KeyspaceCodec {
    fn encode_region_range(&self, start: Vec<u8>, end: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
        let prefix = self.0.to_be_bytes();
        (
            [prefix.as_slice(), start.as_slice()].concat(),
            [prefix.as_slice(), end.as_slice()].concat(),
        )
    }

    fn keyspace_id(&self) -> Option<u32> {
        Some(self.0)
    }
}

/// 内存版亲和组管理器，替代真实的 PD 客户端，用于在测试中
/// 记录亲和组的存储状态以及创建 / 删除接口的调用次数。
#[derive(Default)]
struct MemoryGroups {
    /// 组 ID 到其 key 范围列表的映射，模拟 PD 中保存的亲和组。
    groups: BTreeMap<String, Vec<AffinityGroupKeyRange>>,
    /// 创建接口被调用的次数，用于断言批量行为。
    create_calls: usize,
    /// 删除接口被调用的次数，用于断言批量行为。
    delete_calls: usize,
}

impl AffinityGroupManager for MemoryGroups {
    /// 幂等地创建亲和组：已存在的组保持原有 key 范围不被覆盖。
    fn create_groups_if_not_exists(
        &mut self,
        groups: &BTreeMap<String, Vec<AffinityGroupKeyRange>>,
    ) -> Result<(), String> {
        self.create_calls += 1;
        for (id, ranges) in groups {
            self.groups
                .entry(id.clone())
                .or_insert_with(|| ranges.clone());
        }
        Ok(())
    }

    /// 删除指定 ID 的亲和组（真实实现会带重试，这里直接移除）。
    fn delete_groups_with_retry(&mut self, group_ids: &[String]) -> Result<(), String> {
        self.delete_calls += 1;
        for id in group_ids {
            self.groups.remove(id);
        }
        Ok(())
    }
}

/// 构造测试用的 [`AffinityTable`]：指定表 ID、亲和级别
/// （表级或分区级）以及分区 ID 列表。
fn table(id: i64, affinity: AffinityLevel, partitions: Vec<i64>) -> AffinityTable {
    AffinityTable {
        id,
        name: format!("t{id}"),
        affinity: Some(affinity),
        partition_ids: partitions,
    }
}

/// Go `tablecodec.EncodeTablePrefix` 使用 `codec.EncodeInt`：先翻转符号位，
/// 再以大端序写入，从而让有符号整数的字节序保持可比较。
fn table_prefix(id: i64) -> Vec<u8> {
    let mut key = b"t".to_vec();
    key.extend_from_slice(&((id as u64) ^ (1_u64 << 63)).to_be_bytes());
    key
}

/// 表级亲和：整张表只生成一个亲和组，key 范围覆盖全表数据。
#[test]
fn test_affinity_build_group_definitions_table() {
    let table = table(123, AffinityLevel::Table, Vec::new());
    let groups = build_affinity_group_definitions(Some(&PrefixCodec), Some(&table), None).unwrap();
    assert_eq!(1, groups.len());
    let ranges = &groups[&get_table_affinity_group_id(Some(&PrefixCodec), 123)];
    assert_eq!(1, ranges.len());
    // 编解码器加了 `k:` 前缀，表数据 key 本身以 `t` 开头。
    assert!(ranges[0].start_key.starts_with(b"k:t"));
    assert!(ranges[0].end_key.starts_with(b"k:t"));
    // key 范围严格复用 Go tablecodec 的 memcomparable 有符号整数编码。
    assert_eq!(
        [b"k:".as_slice(), table_prefix(123).as_slice()].concat(),
        ranges[0].start_key
    );
    assert_eq!(
        [b"k:".as_slice(), table_prefix(124).as_slice()].concat(),
        ranges[0].end_key
    );
}

#[test]
fn test_affinity_group_id_includes_keyspace_in_next_gen() {
    let codec = KeyspaceCodec(42);
    let other_codec = KeyspaceCodec(43);

    assert_eq!(
        "_tidb_ks42_t_123",
        get_table_affinity_group_id(Some(&codec), 123)
    );
    assert_eq!(
        "_tidb_ks42_pt_123_p456",
        get_partition_affinity_group_id(Some(&codec), 123, 456)
    );
    assert_ne!(
        get_table_affinity_group_id(Some(&codec), 123),
        get_table_affinity_group_id(Some(&other_codec), 123)
    );
    assert_ne!(
        get_partition_affinity_group_id(Some(&codec), 123, 456),
        get_partition_affinity_group_id(Some(&other_codec), 123, 456)
    );

    let max_group_id =
        get_partition_affinity_group_id(Some(&KeyspaceCodec(16_777_215)), i64::MAX, i64::MAX);
    assert_eq!(
        "_tidb_ks16777215_pt_9223372036854775807_p9223372036854775807",
        max_group_id
    );
    assert_eq!(60, max_group_id.len());
    assert!(
        max_group_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    );

    for target in [&codec, &other_codec] {
        let table = table(123, AffinityLevel::Table, Vec::new());
        let groups = build_affinity_group_definitions(Some(target), Some(&table), None).unwrap();
        let expected_id = format!("_tidb_ks{}_t_123", target.0);
        let range = &groups[&expected_id][0];
        assert_eq!(
            [
                target.0.to_be_bytes().as_slice(),
                table_prefix(123).as_slice()
            ]
            .concat(),
            range.start_key
        );
    }
}

/// 分区级亲和：每个分区各生成一个亲和组；也可以用显式的分区
/// ID 列表覆盖表元信息中的分区（如 TRUNCATE 后替换新分区 ID）。
#[test]
fn test_affinity_build_group_definitions_partition() {
    let table = table(50, AffinityLevel::Partition, vec![1, 3]);
    let groups = build_affinity_group_definitions(None, Some(&table), None).unwrap();
    assert_eq!(2, groups.len());
    for partition_id in [1_i64, 3] {
        let ranges = &groups[&get_partition_affinity_group_id(None, 50, partition_id)];
        assert_eq!(1, ranges.len());
        // 每个分区组的 key 范围为 [分区 ID, 分区 ID + 1) 的 tablecodec 编码。
        assert_eq!(table_prefix(partition_id), ranges[0].start_key);
        assert_eq!(table_prefix(partition_id + 1), ranges[0].end_key);
    }

    // 传入替换分区列表时，按新分区 ID（7、9）生成组定义。
    let replacement = build_affinity_group_definitions(None, Some(&table), Some(&[7, 9])).unwrap();
    assert!(replacement.contains_key(&get_partition_affinity_group_id(None, 50, 7)));
    assert!(replacement.contains_key(&get_partition_affinity_group_id(None, 50, 9)));
}

/// Go 的 int64 加法按二进制补码回绕；最大物理 ID 的结束边界因此编码
/// `i64::MIN`，不能饱和停留在 `i64::MAX`。
#[test]
fn test_affinity_key_range_max_physical_id_wraps_like_go() {
    let table = table(i64::MAX, AffinityLevel::Table, Vec::new());
    let groups = build_affinity_group_definitions(None, Some(&table), None).unwrap();
    let range = &groups[&get_table_affinity_group_id(None, i64::MAX)][0];
    assert_eq!(table_prefix(i64::MAX), range.start_key);
    assert_eq!(table_prefix(i64::MIN), range.end_key);
}

/// 异常路径：分区级亲和但缺少分区信息时应报错；
/// 完全没有表信息时应返回空的组定义集合。
#[test]
fn test_affinity_build_group_definitions_partition_missing() {
    let table = table(1, AffinityLevel::Partition, Vec::new());
    assert_eq!(
        Err(AffinityError::MissingPartitions { table_id: 1 }),
        build_affinity_group_definitions(None, Some(&table), None)
    );
    // 无表信息时不生成任何亲和组。
    assert!(
        build_affinity_group_definitions(None, None, None)
            .unwrap()
            .is_empty()
    );
}

/// 模拟与 PD 的交互流程：创建的幂等性、整表删除、
/// 按指定分区删除，以及 TRUNCATE 分区后为新分区建组。
#[test]
fn test_affinity_pd_interaction() {
    let mut manager = MemoryGroups::default();
    let table_level = table(10, AffinityLevel::Table, Vec::new());
    // 重复创建同一张表的亲和组，结果应保持幂等。
    create_table_affinity_groups(&mut manager, None, Some(&table_level)).unwrap();
    create_table_affinity_groups(&mut manager, None, Some(&table_level)).unwrap();
    assert_eq!(1, manager.groups.len(), "create is idempotent");

    delete_table_affinity_groups(&mut manager, None, Some(&table_level), None).unwrap();
    assert!(manager.groups.is_empty());

    let old = table(20, AffinityLevel::Partition, vec![21, 22]);
    create_table_affinity_groups(&mut manager, None, Some(&old)).unwrap();
    assert_eq!(2, manager.groups.len());
    // 只删除分区 21 对应的组，分区 22 的组应保留。
    delete_table_affinity_groups(&mut manager, None, Some(&old), Some(&[21])).unwrap();
    assert!(
        !manager
            .groups
            .contains_key(&get_partition_affinity_group_id(None, 20, 21))
    );
    assert!(
        manager
            .groups
            .contains_key(&get_partition_affinity_group_id(None, 20, 22))
    );

    // 模拟 TRUNCATE 分区：分区 21 被替换为新分区 23，需要为其新建组。
    let truncated = table(20, AffinityLevel::Partition, vec![23, 22]);
    create_table_affinity_groups(&mut manager, None, Some(&truncated)).unwrap();
    assert!(
        manager
            .groups
            .contains_key(&get_partition_affinity_group_id(None, 20, 23))
    );
}

/// 删库场景：多张表（含分区表）的亲和组应通过一次批量
/// 删除调用全部清理，避免逐表向 PD 发送删除请求。
#[test]
fn test_affinity_drop_database() {
    let mut manager = MemoryGroups::default();
    let tables = vec![
        table(1, AffinityLevel::Table, Vec::new()),
        table(2, AffinityLevel::Table, Vec::new()),
        table(3, AffinityLevel::Partition, vec![31, 32]),
    ];
    for table in &tables {
        create_table_affinity_groups(&mut manager, None, Some(table)).unwrap();
    }
    // 两张表级组 + 表 3 的两个分区组，共 4 个亲和组。
    assert_eq!(4, manager.groups.len());
    batch_delete_table_affinity_groups(&mut manager, None, &tables).unwrap();
    assert!(manager.groups.is_empty());
    // 批量删除只应触发一次 PD 删除调用。
    assert_eq!(
        1, manager.delete_calls,
        "drop database batches the PD delete"
    );
}

#[test]
fn port_d0665b0713_stream_affinity_ids() {
    use crate::affinity::{batch_delete_affinity_group_ids, collect_table_affinity_group_ids};
    let mut ids = std::collections::BTreeSet::new();
    let t = table(10, AffinityLevel::Partition, vec![11, 12]);
    collect_table_affinity_group_ids(None, &t, &mut ids).unwrap();
    collect_table_affinity_group_ids(None, &t, &mut ids).unwrap();
    assert_eq!(ids.len(), 2);
    let previous = ids.clone();
    assert!(
        collect_table_affinity_group_ids(
            None,
            &table(20, AffinityLevel::Partition, vec![]),
            &mut ids
        )
        .is_err()
    );
    assert_eq!(ids, previous);
    let mut manager = MemoryGroups::default();
    batch_delete_affinity_group_ids(&mut manager, &ids).unwrap();
    assert_eq!(manager.delete_calls, 1);
    batch_delete_affinity_group_ids(&mut manager, &Default::default()).unwrap();
    assert_eq!(manager.delete_calls, 1);
}

#[test]
fn port_d0665b0713_append_physical_table_ids() {
    let mut ids = vec![1];
    crate::schema::append_physical_table_ids(
        &mut ids,
        &crate::schema::SchemaTable {
            id: 100,
            partition_ids: vec![101, 102],
        },
    );
    assert_eq!(ids, vec![1, 100, 101, 102]);
}

#[test]
fn port_d0665b0713_batch_affinity_error_propagates() {
    struct FailingPd;
    impl AffinityGroupManager for FailingPd {
        fn create_groups_if_not_exists(
            &mut self,
            _: &BTreeMap<String, Vec<AffinityGroupKeyRange>>,
        ) -> Result<(), String> {
            unreachable!()
        }
        fn delete_groups_with_retry(&mut self, ids: &[String]) -> Result<(), String> {
            assert_eq!(ids, &["group".to_owned()]);
            Err("PD unavailable".to_owned())
        }
    }
    assert_eq!(
        crate::affinity::batch_delete_affinity_group_ids(
            &mut FailingPd,
            &std::collections::BTreeSet::from(["group".to_owned()])
        ),
        Err(AffinityError::Backend("PD unavailable".to_owned()))
    );
}

use crate::job_worker::JobExecutionContext;
use crate::partition::{finish_truncate_partitions, prepare_truncate_partitions};
use astersql_kv::{Context, Storage, Transaction};
use astersql_meta::TransactionMutator;
use astersql_meta_model::ast::NewCIStr;
use astersql_meta_model::group_2::{GetTruncateTableArgs, JobArgsCompat, TruncateTableArgs};
use astersql_meta_model::group_3::{ACTION_TRUNCATE_TABLE, Job, JobState, JobVersion};
use astersql_meta_model::{
    DBInfo, PartitionDefinition, PartitionInfo, SchemaState, TableAffinityInfo, TableInfo,
};
use astersql_store_mockstore_mockstorage::{KVStore, NewMockStorage};

fn truncate_source(level: &str) -> TableInfo {
    TableInfo {
        ID: 2,
        Name: NewCIStr("t"),
        State: SchemaState::Public,
        Affinity: Some(TableAffinityInfo {
            Level: level.into(),
        }),
        Partition: Some(PartitionInfo {
            Enable: true,
            Num: 2,
            Definitions: vec![
                PartitionDefinition {
                    ID: 3,
                    Name: NewCIStr("p0"),
                    ..Default::default()
                },
                PartitionDefinition {
                    ID: 4,
                    Name: NewCIStr("p1"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
        ..Default::default()
    }
}

type Rules = BTreeMap<String, Vec<AffinityGroupKeyRange>>;

fn rules(t: &TableInfo) -> Rules {
    let level = match t.Affinity.as_ref().unwrap().Level.as_str() {
        "partition" => AffinityLevel::Partition,
        "table" => AffinityLevel::Table,
        other => panic!("unexpected level {other}"),
    };
    let ids = t
        .GetPartitionInfo()
        .into_iter()
        .flat_map(|p| p.Definitions.iter())
        .map(|d| d.ID)
        .collect();
    build_affinity_group_definitions(None, Some(&table(t.ID, level, ids)), None).unwrap()
}

#[test]
fn TestAffinityTruncatePartitionCreateResponseLoss() {
    use std::cell::RefCell;
    let before = truncate_source("partition");
    let original = rules(&before);
    for fail_delete in [false, true] {
        let pd = RefCell::new(original.clone());
        let result = prepare_truncate_partitions(
            &before,
            &[7],
            |target| {
                let new = rules(target);
                assert_eq!(new.len(), 1);
                assert!(new.contains_key("_tidb_pt_2_p7"));
                pd.borrow_mut().extend(new);
                Err("injected response loss".into())
            },
            || -> Result<(), String> { panic!("must not publish or clean indexes") },
            |target| {
                if fail_delete {
                    return Err("delete failed".into());
                }
                for id in rules(target).keys() {
                    pd.borrow_mut().remove(id);
                }
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err(), "injected response loss");
        let mut expected = original.clone();
        if fail_delete {
            expected.extend(rules(&crate::affinity::affinity_target(&before, 2, &[7])));
        }
        assert_eq!(pd.into_inner(), expected);
    }
}

#[test]
fn TestAffinityTruncatePartitionCancelDuringCreate() {
    use std::cell::Cell;
    let before = truncate_source("partition");
    let stored = Cell::new(false);
    let cancelled = Cell::new(false);
    let result = prepare_truncate_partitions(
        &before,
        &[7],
        |target| {
            assert_eq!(rules(target).len(), 1);
            stored.set(true);
            cancelled.set(true);
            Err("context cancelled".into())
        },
        || -> Result<(), String> { panic!("cancelled") },
        |target| {
            assert!(cancelled.get() && stored.replace(false));
            assert!(rules(target).contains_key("_tidb_pt_2_p7"));
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err(), "context cancelled");
    assert!(!stored.get());
}

#[test]
fn TestAffinityTruncatePartitionFailure() {
    let before = truncate_source("partition");
    for failure in ["create", "update", "cancel"] {
        let mut removed = Rules::new();
        let mut visible = vec![3, 4];
        let result = prepare_truncate_partitions(
            &before,
            &[7],
            |_| {
                if failure == "create" {
                    Err(failure.into())
                } else {
                    Ok(())
                }
            },
            || {
                if failure != "create" {
                    return Err(failure.into());
                }
                visible[0] = 7;
                Ok(())
            },
            |target| {
                removed = rules(target);
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err(), failure);
        assert_eq!(visible, [3, 4]);
        assert_eq!(removed.len(), 1);
        assert!(removed.contains_key("_tidb_pt_2_p7"));
    }
    let mut current = before.clone();
    let pd = std::cell::RefCell::new(rules(&before));
    prepare_truncate_partitions(
        &before,
        &[7],
        |target| {
            pd.borrow_mut().extend(rules(target));
            Ok(())
        },
        || {
            current.Partition.as_mut().unwrap().Definitions[0].ID = 7;
            Ok(())
        },
        |_| panic!("successful publication"),
    )
    .unwrap();
    let mut attempts = 0;
    finish_truncate_partitions(
        &current,
        &[3],
        || false,
        |target| {
            attempts += 1;
            if attempts == 1 {
                return Err("finalization failure".into());
            }
            pd.borrow_mut().extend(rules(target));
            Ok(())
        },
        |target| {
            for id in rules(target).keys() {
                pd.borrow_mut().remove(id);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(pd.into_inner(), rules(&current));
}

struct TruncateContext<'a> {
    txn: &'a mut dyn Transaction,
    groups: &'a mut Rules,
    policy: bool,
    updated: bool,
    rollback: bool,
    failure: &'static str,
}

impl JobExecutionContext for TruncateContext<'_> {
    fn with_transaction(
        &mut self,
        operation: &mut dyn FnMut(&mut dyn Transaction) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<u8>, String> {
        operation(self.txn)
    }
    fn mark_must_rollback_transaction_on_error(&mut self) {
        self.rollback = true;
    }
    fn must_rollback_transaction_on_error(&self) -> bool {
        self.rollback
    }
    fn update_table_labels(
        &mut self,
        _: &str,
        _: &str,
        _: &str,
        _: &TableInfo,
        _: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn masking_policy_timestamp(&mut self) -> Result<String, String> {
        Ok("2026-12-01 12:00:00".into())
    }
    fn query(&mut self, _: &str, label: &str) -> Result<Vec<Vec<String>>, String> {
        match label {
            "query-masking-policy" => {
                assert!(self.rollback);
                if self.policy {
                    let mut row = vec![String::new(); 14];
                    for i in [0, 4, 6] {
                        row[i] = "2".into();
                    }
                    row[8] = "ENABLED".into();
                    for i in [11, 12] {
                        row[i] = self.masking_policy_timestamp()?;
                    }
                    return Ok(vec![row]);
                }
            }
            "update-masking-policy-table-id" => self.updated = true,
            "publish-schema-change" if self.failure == "notify" => return Err("notify".into()),
            "publish-schema-change" => (),
            other => panic!("unexpected SQL {other}"),
        }
        Ok(Vec::new())
    }
    fn create_table_affinity(&mut self, t: &TableInfo) -> Result<(), String> {
        assert_eq!(self.updated, self.policy);
        if self.failure == "create" {
            return Err("create".into());
        }
        self.groups.extend(rules(t));
        if self.failure == "response loss" {
            return Err("response loss".into());
        }
        Ok(())
    }
    fn delete_drop_table_affinity(&mut self, t: &TableInfo) -> Result<(), String> {
        for id in rules(t).keys() {
            self.groups.remove(id);
        }
        Ok(())
    }
}

fn seed_truncate(
    store: &dyn Storage,
    source: &TableInfo,
    version: JobVersion,
    new_ids: Vec<i64>,
) -> Job {
    let mut txn = store.Begin(&[]).unwrap();
    let mut meta = TransactionMutator::new(txn.as_mut());
    meta.create_database(&DBInfo {
        ID: 1,
        Name: NewCIStr("test"),
        State: SchemaState::Public,
        ..Default::default()
    })
    .unwrap();
    meta.create_table(1, source).unwrap();
    astersql_kv::IncInt64(
        txn.as_mut(),
        &astersql_meta::transaction_meta_string_key(b"NextGlobalID"),
        20,
    )
    .unwrap();
    txn.Commit(&Context::default()).unwrap();
    let mut job = Job {
        id: 10,
        schema_id: 1,
        schema_name: "test".into(),
        table_id: 2,
        tp: ACTION_TRUNCATE_TABLE,
        state: JobState::Running,
        version,
        ..Default::default()
    };
    job.FillArgs(TruncateTableArgs {
        NewTableID: 5,
        NewPartitionIDs: new_ids,
        ..Default::default()
    });
    Job::decode(&job.encode(true).unwrap()).unwrap()
}

fn run_truncate_case(level: &str, policy: bool, failure: &'static str, version: JobVersion) {
    let store = NewMockStorage(KVStore::NewMemory(), None).unwrap();
    let source = truncate_source(level);
    let mut job = seed_truncate(store.as_ref(), &source, version, vec![6, 7]);
    let mut groups = rules(&source);
    let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
    let mut ctx = TruncateContext {
        txn: txn.as_mut(),
        groups: &mut groups,
        policy,
        updated: false,
        rollback: false,
        failure,
    };
    let result = crate::persistent_actions::step(&mut ctx, &mut job);
    assert!(ctx.must_rollback_transaction_on_error());
    let replacement = crate::affinity::affinity_target(&source, 5, &[6, 7]);
    let mut expected = rules(&source);
    if failure != "create" {
        expected.extend(rules(&replacement));
    }
    assert_eq!(groups, expected);
    if failure.is_empty() {
        assert!(result.unwrap() > 0);
        assert_eq!(job.state, JobState::Done);
        txn.Commit(&Context::default()).unwrap();
    } else {
        assert!(result.unwrap_err().contains(failure));
        if failure == "notify" {
            assert_eq!(job.state, JobState::Running);
            job.state = JobState::Cancelled;
        }
        assert_eq!(job.state, JobState::Cancelled);
        txn.Rollback().unwrap();
    }
    let mut job = Job::decode(&job.encode(false).unwrap()).unwrap();
    let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
    let meta = TransactionMutator::new(txn.as_mut());
    let old = meta.get_table(1, 2).unwrap();
    let new = meta.get_table(1, 5).unwrap();
    if failure.is_empty() {
        assert!(old.is_none());
        assert_eq!(rules(&new.unwrap()), rules(&replacement));
    } else {
        assert!(new.is_none());
        assert_eq!(
            astersql_meta_model::EncodeTableInfo(&old.unwrap()).unwrap(),
            astersql_meta_model::EncodeTableInfo(&source).unwrap()
        );
    }
    let mut ctx = TruncateContext {
        txn: txn.as_mut(),
        groups: &mut groups,
        policy,
        updated: false,
        rollback: false,
        failure: "",
    };
    for _ in 0..2 {
        crate::affinity::cleanup_truncate_table(&mut ctx, &mut job).unwrap();
    }
    assert_eq!(
        groups,
        if failure.is_empty() {
            rules(&replacement)
        } else {
            rules(&source)
        }
    );
}

#[test]
fn TestAffinityTruncateTableFailureAtomicity() {
    for policy in [false, true] {
        for failure in ["create", "response loss", ""] {
            run_truncate_case("table", policy, failure, JobVersion::V2);
        }
    }
}

#[test]
fn TestAffinityTruncateTableCancelKeepsOriginalGroups() {
    for level in ["table", "partition"] {
        for version in [JobVersion::V1, JobVersion::V2] {
            run_truncate_case(level, false, "notify", version);
            run_truncate_case(level, false, "", version);
        }
    }
}

#[test]
fn TestAffinityTruncateTablePartitionGrowth() {
    for version in [JobVersion::V1, JobVersion::V2] {
        for abort in [false, true] {
            let store = NewMockStorage(KVStore::NewMemory(), None).unwrap();
            let source = truncate_source("partition");
            let mut job = seed_truncate(store.as_ref(), &source, version, vec![6]);
            let submitted = job.encode(false).unwrap();
            let mut groups = rules(&source);
            for discard in [abort, false] {
                let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
                let mut ctx = TruncateContext {
                    txn: txn.as_mut(),
                    groups: &mut groups,
                    policy: false,
                    updated: false,
                    rollback: false,
                    failure: "",
                };
                assert_eq!(crate::persistent_actions::step(&mut ctx, &mut job), Ok(0));
                assert_eq!(groups, rules(&source));
                if !discard {
                    txn.Commit(&Context::default()).unwrap();
                    break;
                }
                txn.Rollback().unwrap();
                let mut other = Storage::Begin(store.as_ref(), &[]).unwrap();
                let unrelated = astersql_kv::IncInt64(
                    other.as_mut(),
                    &astersql_meta::transaction_meta_string_key(b"NextGlobalID"),
                    1,
                )
                .unwrap();
                assert_eq!(unrelated, 21);
                other.Commit(&Context::default()).unwrap();
                job = Job::decode(&submitted).unwrap();
            }
            job = Job::decode(&job.encode(false).unwrap()).unwrap();
            let ids = GetTruncateTableArgs(&mut job).unwrap().NewPartitionIDs;
            assert_eq!(ids, [6, if abort { 22 } else { 21 }]);
            let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
            let mut ctx = TruncateContext {
                txn: txn.as_mut(),
                groups: &mut groups,
                policy: false,
                updated: false,
                rollback: false,
                failure: if abort { "" } else { "response loss" },
            };
            let result = crate::persistent_actions::step(&mut ctx, &mut job);
            let target = crate::affinity::affinity_target(&source, 5, &ids);
            let mut both = rules(&source);
            both.extend(rules(&target));
            assert_eq!(groups, both);
            if abort {
                result.unwrap();
                txn.Commit(&Context::default()).unwrap();
            } else {
                assert_eq!(result.unwrap_err(), "response loss");
                txn.Rollback().unwrap();
            }
            let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
            let mut ctx = TruncateContext {
                txn: txn.as_mut(),
                groups: &mut groups,
                policy: false,
                updated: false,
                rollback: false,
                failure: "",
            };
            crate::affinity::cleanup_truncate_table(&mut ctx, &mut job).unwrap();
            assert_eq!(
                groups,
                if abort {
                    rules(&target)
                } else {
                    rules(&source)
                }
            );
        }
    }
}

#[test]
fn cancelled_create_batch_shadow_and_partition_keep_committed_groups() {
    use astersql_meta_model::group_3 as m;
    for version in [JobVersion::V1, JobVersion::V2] {
        let store = NewMockStorage(KVStore::NewMemory(), None).unwrap();
        let existing = truncate_source("partition");
        let mut job = seed_truncate(store.as_ref(), &existing, version, vec![]);
        let unused = crate::affinity::affinity_target(&existing, 9, &[10, 11]);
        let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
        let mut groups = rules(&existing);
        let mut ctx = TruncateContext {
            txn: txn.as_mut(),
            groups: &mut groups,
            policy: false,
            updated: false,
            rollback: false,
            failure: "",
        };
        job.state = JobState::Cancelled;
        for action in [
            m::ACTION_CREATE_TABLE,
            m::ACTION_CREATE_MATERIALIZED_VIEW_SHADOW,
            m::ACTION_CREATE_TABLES,
        ] {
            job.tp = action;
            let mut tables = vec![&unused];
            if action == m::ACTION_CREATE_TABLES {
                tables.push(&existing);
            }
            ctx.groups.extend(rules(&unused));
            // PD can accept only the first range before the response is lost.
            ctx.groups.remove("_tidb_pt_9_p11");
            job.raw_args = serde_json::to_vec(&match (action, version) {
                (m::ACTION_CREATE_TABLES, JobVersion::V1) => serde_json::json!([tables, false]),
                (m::ACTION_CREATE_TABLES, JobVersion::V2) => {
                    serde_json::json!({"tables":[{"table_info":unused},{"table_info":existing}]})
                }
                (_, JobVersion::V1) => serde_json::json!([unused, false]),
                (_, JobVersion::V2) => serde_json::json!({"table_info":unused}),
            })
            .unwrap();
            job.args.clear();
            crate::affinity::cleanup_job(&mut ctx, &mut job).unwrap();
            assert_eq!(*ctx.groups, rules(&existing));
        }
        job.tp = m::ACTION_CREATE_TABLE;
        job.raw_args = serde_json::to_vec(&if version == JobVersion::V1 {
            serde_json::json!([existing, true])
        } else {
            serde_json::json!({"table_info":existing,"fk_check":true})
        })
        .unwrap();
        job.args.clear();
        crate::affinity::cleanup_job(&mut ctx, &mut job).unwrap();
        assert_eq!(*ctx.groups, rules(&existing));
        job.tp = m::ACTION_TRUNCATE_TABLE_PARTITION;
        job.FillArgs(TruncateTableArgs {
            OldPartitionIDs: vec![99, 4],
            NewPartitionIDs: vec![3, 7],
            ..Default::default()
        });
        job.encode(true).unwrap();
        job.args.clear();
        ctx.groups
            .extend(rules(&crate::affinity::affinity_target(&existing, 2, &[7])));
        crate::affinity::cleanup_job(&mut ctx, &mut job).unwrap();
        assert_eq!(*ctx.groups, rules(&existing));
    }
}

#[test]
fn truncate_partition_stale_ids_only_affect_matches() {
    use crate::partition::{
        PartitionDefinition, PartitionInfo, PartitionedTableInfo, truncate_table_partitions,
    };
    let mut table = PartitionedTableInfo {
        partition: Some(PartitionInfo {
            definitions: vec![PartitionDefinition {
                id: 4,
                ..Default::default()
            }],
            ..Default::default()
        }),
        tiflash_available_partition_ids: vec![3, 4],
        ..Default::default()
    };
    let (old, new) = truncate_table_partitions(&mut table, &[3, 4], &[7, 8]).unwrap();
    assert_eq!((old.len(), new.len(), old[0].id, new[0].id), (1, 1, 4, 8));
    assert_eq!(table.tiflash_available_partition_ids, [3]);
    let (old, new) = truncate_table_partitions(&mut table, &[3, 4], &[7, 8]).unwrap();
    assert!(old.is_empty() && new.is_empty());
    prepare_truncate_partitions(
        &truncate_source("partition"),
        &[],
        |_| panic!(),
        || Ok(()),
        |_| panic!(),
    )
    .unwrap();
    finish_truncate_partitions(
        &truncate_source("partition"),
        &[],
        || false,
        |_| panic!(),
        |_| panic!(),
    )
    .unwrap();
}

#[test]
#[allow(non_snake_case)]
fn TestAffinityMViewOutOfPlaceCutoverCleanup() {
    use astersql_meta_model::group_2::RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs;
    use astersql_meta_model::group_3::ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER;
    let store = NewMockStorage(KVStore::NewMemory(), None).unwrap();
    let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
    let mut old = truncate_source("table");
    old.Partition = None;
    let mut shadow = old.clone();
    shadow.ID = 11;
    for version in [JobVersion::V1, JobVersion::V2] {
        for (state, has_affinity) in [
            (JobState::Cancelled, true),
            (JobState::Done, false),
            (JobState::Done, true),
        ] {
            let mut job = Job {
                version,
                state,
                tp: ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER,
                ..Default::default()
            };
            job.FillArgs(RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs {
                OldMViewID: old.ID,
                ShadowTableID: shadow.ID,
                OldMViewHasAffinity: has_affinity,
                ..Default::default()
            });
            // A new owner only has the durable job, without the step's argument cache.
            let mut restored = Job::decode(&job.encode(true).unwrap()).unwrap();
            let mut groups = rules(&shadow);
            groups.extend(rules(&old));
            let mut ctx = TruncateContext {
                txn: txn.as_mut(),
                groups: &mut groups,
                policy: false,
                updated: false,
                rollback: false,
                failure: "",
            };
            crate::affinity::cleanup_job(&mut ctx, &mut restored).unwrap();
            let mut expected = rules(&shadow);
            if state != JobState::Done || !has_affinity {
                expected.extend(rules(&old));
            }
            assert_eq!(groups, expected);
        }
    }
}
