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

// 按物理 ID（表或分区）查找表元信息。
//
// InfoSchema V1 对分区查找代价高；快照 getter 在首次需要分区反查时建立一次
// 分区→表映射，V2 则直接走 InfoSchema 索引。physical_id 可能是表 ID 或分区 ID。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// 分区定义：分区 ID 与名称。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PartitionDefinition {
    pub id: i64,
    pub name: String,
}

/// 表元数据：物理表 ID、库表名及分区列表。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TableMeta {
    pub id: i64,
    pub schema_name: String,
    pub table_name: String,
    pub partitions: Vec<PartitionDefinition>,
}

/// 轻量表条目：仅 ID 与库表名，用于初始化统计等路径。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TableItem {
    pub id: i64,
    pub schema_name: String,
    pub table_name: String,
}

/// 信息模式（InfoSchema）抽象：按版本与 ID 查询表/分区元数据。
pub trait InfoSchema: Send + Sync {
    fn schema_meta_version(&self) -> i64;
    fn is_v2(&self) -> bool;
    fn table_by_id(&self, physical_id: i64) -> Option<Arc<TableMeta>>;
    fn find_table_by_partition_id(&self, partition_id: i64) -> Option<Arc<TableMeta>>;
    fn table_id_by_partition_id(&self, partition_id: i64) -> Option<i64> {
        self.find_table_by_partition_id(partition_id)
            .map(|table| table.id)
    }
    fn table_item_by_id(&self, id: i64) -> Option<TableItem>;
    fn table_item_by_partition_id(&self, partition_id: i64) -> Option<TableItem>;
    fn partitioned_tables(&self) -> Vec<Arc<TableMeta>>;
}

/// 统计侧通用表信息查找接口。
pub trait TableInfoGetter: Send + Sync {
    fn table_info_by_id(
        &self,
        info_schema: &dyn InfoSchema,
        physical_id: i64,
    ) -> Option<Arc<TableMeta>>;
}

/// 无状态的通用 `TableInfoGetter` 实现。
#[derive(Default)]
pub struct CachedTableInfoGetter;

impl CachedTableInfoGetter {
    /// 构造无状态的通用 getter。
    pub fn new() -> Self {
        Self::default()
    }
}

impl TableInfoGetter for CachedTableInfoGetter {
    fn table_info_by_id(
        &self,
        info_schema: &dyn InfoSchema,
        physical_id: i64,
    ) -> Option<Arc<TableMeta>> {
        // 先按表 ID，再按分区 ID 反查所属表
        info_schema
            .table_by_id(physical_id)
            .or_else(|| info_schema.find_table_by_partition_id(physical_id))
    }
}

/// Per-InfoSchema-snapshot physical-ID lookup used by stats initialization and
/// delta dumping. V1 builds its partition map on first use; V2 uses its indexed lookup.
pub struct SnapshotTableInfoGetter<'a> {
    info_schema: &'a dyn InfoSchema,
    partition_to_table: OnceLock<HashMap<i64, i64>>,
    is_v2: bool,
}

impl<'a> SnapshotTableInfoGetter<'a> {
    /// Capture one schema snapshot without sharing mutable caches across versions.
    pub fn new(info_schema: &'a dyn InfoSchema) -> Self {
        let is_v2 = info_schema.is_v2();
        Self {
            info_schema,
            partition_to_table: OnceLock::new(),
            is_v2,
        }
    }

    /// Return the parent table ID only when `physical_id` is a partition.
    pub fn parent_table_id(&self, physical_id: i64) -> Option<i64> {
        if self.is_v2 {
            self.info_schema.table_id_by_partition_id(physical_id)
        } else {
            self.partition_to_table
                .get_or_init(|| build_partition_id_to_table_id(self.info_schema))
                .get(&physical_id)
                .copied()
        }
    }

    /// Resolve a physical table or partition to parent table metadata.
    pub fn table_info_by_id(&self, physical_id: i64) -> Option<Arc<TableMeta>> {
        self.info_schema.table_by_id(physical_id).or_else(|| {
            self.parent_table_id(physical_id)
                .and_then(|table_id| self.info_schema.table_by_id(table_id))
        })
    }

    /// Resolve a physical table or partition to its lightweight parent item.
    pub fn table_item_by_id(&self, physical_id: i64) -> Option<TableItem> {
        self.info_schema.table_item_by_id(physical_id).or_else(|| {
            self.parent_table_id(physical_id)
                .and_then(|table_id| self.info_schema.table_item_by_id(table_id))
        })
    }
}

/// 遍历所有分区表，构建「分区 ID → 所属表 ID」映射。
pub fn build_partition_id_to_table_id(info_schema: &dyn InfoSchema) -> HashMap<i64, i64> {
    let mut mapping = HashMap::new();
    for table in info_schema.partitioned_tables() {
        for partition in &table.partitions {
            mapping.insert(partition.id, table.id);
        }
    }
    mapping
}

/// 构造默认的带缓存表信息 getter。
pub fn new_table_info_getter() -> Arc<dyn TableInfoGetter> {
    Arc::new(CachedTableInfoGetter::new())
}
