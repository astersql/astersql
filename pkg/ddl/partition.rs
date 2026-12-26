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

// 表分区（partition）元信息构建、校验与 DDL 辅助逻辑。
//
// 分区把一张逻辑表按 RANGE / LIST / HASH / KEY 等策略切成多个物理分片，
// 便于数据管理与裁剪。本模块负责：根据建表选项生成 `PartitionInfo`、
// 校验边界与列类型、增删截断重组分区、exchange（与普通表互换物理 ID）、
// TiFlash 副本可用性检查，以及把分区定义格式化为 SHOW CREATE 片段。

use std::collections::{BTreeMap, BTreeSet};

use crate::index::{ColumnInfo, IndexInfo};

/// RANGE 分区上界关键字 MAXVALUE 的字面量。
pub const PARTITION_MAX_VALUE: &str = "MAXVALUE";
/// 单表允许的最大分区数（与 MySQL/TiDB 上限对齐）。
pub const PARTITION_COUNT_LIMIT: usize = 8192;

/// 分区策略类型。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PartitionType {
    #[default]
    None,
    Range,
    List,
    Hash,
    Key,
}

/// 分区边界或 LIST 取值中的单个常量。
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum PartitionValue {
    MinValue,
    Null,
    Int(i64),
    UInt(u64),
    String(String),
    MaxValue,
    Default,
}

impl PartitionValue {
    /// 格式化为 SQL 字面量（含转义与非 ASCII 的 `_binary 0x...`）。
    fn sql(&self) -> String {
        match self {
            Self::MinValue => "MINVALUE".to_owned(),
            Self::Null => "NULL".to_owned(),
            Self::Int(value) => value.to_string(),
            Self::UInt(value) => value.to_string(),
            Self::String(value) if value.is_ascii() => {
                format!("'{}'", value.replace('\'', "''"))
            }
            Self::String(value) => format!("_binary 0x{}", encode_hex(value.as_bytes())),
            Self::MaxValue => PARTITION_MAX_VALUE.to_owned(),
            Self::Default => "DEFAULT".to_owned(),
        }
    }
}

/// 单个分区定义：名称、边界/取值、注释与放置策略。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PartitionDefinition {
    pub id: i64,
    pub name: String,
    /// RANGE 的 VALUES LESS THAN 上界元组。
    pub less_than: Vec<PartitionValue>,
    /// LIST 的 VALUES IN 取值集合。
    pub in_values: Vec<Vec<PartitionValue>>,
    pub comment: String,
    pub placement_policy: Option<String>,
}

/// 表级分区元信息，含进行中的 adding/dropping 定义（DDL 状态机中间态）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PartitionInfo {
    pub partition_type: PartitionType,
    pub enabled: bool,
    pub expression: String,
    pub columns: Vec<String>,
    /// KEY 分区未显式指定列时，从主键推导后置为 true。
    pub empty_columns: bool,
    pub number: usize,
    pub definitions: Vec<PartitionDefinition>,
    pub adding_definitions: Vec<PartitionDefinition>,
    pub dropping_definitions: Vec<PartitionDefinition>,
    pub new_table_id: Option<i64>,
}

/// 临时表类型；临时表不允许建分区。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TemporaryTableType {
    #[default]
    None,
    Local,
    Global,
}

/// 带分区元信息的表快照，供本模块各校验/变更函数使用。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PartitionedTableInfo {
    pub id: i64,
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub partition: Option<PartitionInfo>,
    pub temporary_type: TemporaryTableType,
    /// 已确认 TiFlash 副本可用的分区物理 ID 列表。
    pub tiflash_available_partition_ids: Vec<i64>,
}

/// 分区相关错误码集合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PartitionError {
    UnsupportedType,
    SubpartitionUnsupported,
    NoPartitions,
    TooManyPartitions,
    DuplicatePartitionName(String),
    DuplicatePartitionColumn(String),
    PartitionColumnNotFound(String),
    InvalidPartitionColumnType(String),
    WrongValues,
    RangeNotIncreasing,
    MaxValueNotLast,
    DuplicateListValue(Vec<PartitionValue>),
    DefaultPartitionNotLast,
    PartitionNotFound(String),
    DropAllPartitions,
    TemporaryTablePartition,
    UniqueKeyMissingPartitionColumns(String),
    PartialIndexUnsupported,
    PlacementPolicyMismatch,
    ExchangeSchemaMismatch,
    InvalidExpression,
    ReplicaUnavailable,
    IdCountMismatch,
}

/// CREATE TABLE ... PARTITION BY ... 的解析结果选项。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PartitionOptions {
    pub partition_type: PartitionType,
    pub expression: String,
    pub columns: Vec<String>,
    pub number: usize,
    pub definitions: Vec<PartitionDefinition>,
    pub has_subpartition: bool,
    pub linear: bool,
}

/// 根据建表分区选项填充 `table.partition`，返回警告列表（如忽略 LINEAR）。
pub fn build_table_partition_info(
    table: &mut PartitionedTableInfo,
    options: Option<PartitionOptions>,
) -> Result<Vec<String>, PartitionError> {
    let Some(options) = options else {
        return Ok(Vec::new());
    };
    if options.has_subpartition
        && matches!(
            options.partition_type,
            PartitionType::Hash | PartitionType::Key
        )
    {
        return Err(PartitionError::SubpartitionUnsupported);
    }
    let mut warnings = Vec::new();
    if options.linear {
        warnings.push("LINEAR partitioning is treated as non-linear".to_owned());
    }
    if options.partition_type == PartitionType::None {
        warnings.push("unsupported partition type; table remains unpartitioned".to_owned());
        return Ok(warnings);
    }
    check_add_partition_on_temporary_mode(table)?;
    check_partition_count(options.number.max(options.definitions.len()))?;
    let mut info = PartitionInfo {
        partition_type: options.partition_type,
        enabled: true,
        expression: options.expression,
        columns: options.columns,
        empty_columns: false,
        number: options.number,
        ..PartitionInfo::default()
    };
    // KEY 未指定列时回退到主键列。
    if info.partition_type == PartitionType::Key && info.columns.is_empty() {
        if let Some(primary) = table.indexes.iter().find(|index| index.primary) {
            info.columns = primary
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect();
            info.empty_columns = true;
        }
    }
    check_partition_columns(table, &info)?;
    info.definitions = build_partition_definitions(&info, options.definitions)?;
    check_partition_definition_constraints(&info)?;
    check_partition_keys_constraints(table, &info)?;
    if table.indexes.iter().any(|index| index.condition.is_some()) {
        return Err(PartitionError::PartialIndexUnsupported);
    }
    info.number = info.definitions.len();
    table.partition = Some(info);
    Ok(warnings)
}

/// 按分区类型补齐或校验定义列表（HASH/KEY 可按 number 自动生成 p0..pn）。
pub fn build_partition_definitions(
    info: &PartitionInfo,
    definitions: Vec<PartitionDefinition>,
) -> Result<Vec<PartitionDefinition>, PartitionError> {
    let result = match info.partition_type {
        PartitionType::Hash | PartitionType::Key => {
            if info.number == 0 {
                return Err(PartitionError::NoPartitions);
            }
            let mut result = Vec::with_capacity(info.number);
            for index in 0..info.number {
                result.push(definitions.get(index).cloned().unwrap_or_else(|| {
                    PartitionDefinition {
                        name: format!("p{index}"),
                        ..PartitionDefinition::default()
                    }
                }));
            }
            result
        }
        PartitionType::Range => {
            if definitions.is_empty() {
                return Err(PartitionError::NoPartitions);
            }
            for definition in &definitions {
                if definition.less_than.is_empty() || !definition.in_values.is_empty() {
                    return Err(PartitionError::WrongValues);
                }
            }
            definitions
        }
        PartitionType::List => {
            if definitions.is_empty() {
                return Err(PartitionError::NoPartitions);
            }
            for definition in &definitions {
                if !definition.less_than.is_empty() {
                    return Err(PartitionError::WrongValues);
                }
            }
            definitions
        }
        PartitionType::None => return Err(PartitionError::UnsupportedType),
    };
    check_partition_names_unique(&result)?;
    Ok(result)
}

/// 按类型校验分区定义的取值约束（RANGE 递增、LIST 唯一等）。
pub fn check_partition_definition_constraints(info: &PartitionInfo) -> Result<(), PartitionError> {
    check_partition_names_unique(&info.definitions)?;
    match info.partition_type {
        PartitionType::Range => check_range_partition_values(&info.definitions),
        PartitionType::List => check_list_partition_values(&info.definitions),
        PartitionType::Hash | PartitionType::Key => {
            if info.definitions.is_empty() {
                Err(PartitionError::NoPartitions)
            } else {
                Ok(())
            }
        }
        PartitionType::None => Ok(()),
    }
}

/// 检查 RANGE 上界严格递增，且 MAXVALUE 只能出现在最后一个分区。
pub fn check_range_partition_values(
    definitions: &[PartitionDefinition],
) -> Result<(), PartitionError> {
    let mut previous: Option<&[PartitionValue]> = None;
    for (index, definition) in definitions.iter().enumerate() {
        if definition
            .less_than
            .iter()
            .any(|value| *value == PartitionValue::Null)
        {
            return Err(PartitionError::WrongValues);
        }
        if definition
            .less_than
            .iter()
            .any(|value| *value == PartitionValue::MaxValue)
            && index + 1 != definitions.len()
        {
            return Err(PartitionError::MaxValueNotLast);
        }
        // 相邻分区上界必须严格小于关系（字典序比较元组）。
        if let Some(previous) = previous {
            if compare_partition_tuple(previous, &definition.less_than) != std::cmp::Ordering::Less
            {
                return Err(PartitionError::RangeNotIncreasing);
            }
        }
        previous = Some(&definition.less_than);
    }
    Ok(())
}

/// 检查 LIST 取值不重复，DEFAULT 分区必须位于最后且唯一。
pub fn check_list_partition_values(
    definitions: &[PartitionDefinition],
) -> Result<(), PartitionError> {
    let mut values = BTreeSet::new();
    let mut default_seen = false;
    for (definition_index, definition) in definitions.iter().enumerate() {
        for tuple in &definition.in_values {
            if tuple.len() == 1 && tuple[0] == PartitionValue::Default {
                if default_seen || definition_index + 1 != definitions.len() {
                    return Err(PartitionError::DefaultPartitionNotLast);
                }
                default_seen = true;
                continue;
            }
            if !values.insert(tuple.clone()) {
                return Err(PartitionError::DuplicateListValue(tuple.clone()));
            }
        }
    }
    Ok(())
}

/// 字典序比较两个分区边界元组。
fn compare_partition_tuple(
    left: &[PartitionValue],
    right: &[PartitionValue],
) -> std::cmp::Ordering {
    for (left, right) in left.iter().zip(right) {
        let order = left.cmp(right);
        if order != std::cmp::Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

/// 分区名在忽略大小写后必须唯一。
pub fn check_partition_names_unique(
    definitions: &[PartitionDefinition],
) -> Result<(), PartitionError> {
    let mut names = BTreeSet::new();
    for definition in definitions {
        if !names.insert(definition.name.to_lowercase()) {
            return Err(PartitionError::DuplicatePartitionName(
                definition.name.clone(),
            ));
        }
    }
    Ok(())
}

/// 新增分区名不得与已有分区冲突。
pub fn check_add_partition_name_unique(
    existing: &[PartitionDefinition],
    adding: &[PartitionDefinition],
) -> Result<(), PartitionError> {
    let mut names: BTreeSet<String> = existing
        .iter()
        .map(|definition| definition.name.to_lowercase())
        .collect();
    for definition in adding {
        if !names.insert(definition.name.to_lowercase()) {
            return Err(PartitionError::DuplicatePartitionName(
                definition.name.clone(),
            ));
        }
    }
    Ok(())
}

/// 校验 ADD PARTITION 的名称与取值是否可拼接到现有分区定义上。
pub fn check_add_partition_value(
    existing: &PartitionInfo,
    adding: &PartitionInfo,
) -> Result<(), PartitionError> {
    check_add_partition_name_unique(&existing.definitions, &adding.definitions)?;
    match existing.partition_type {
        PartitionType::Range => {
            let Some(last) = existing.definitions.last() else {
                return Ok(());
            };
            // 已有 MAXVALUE 分区时无法再追加 RANGE 分区。
            if last
                .less_than
                .iter()
                .any(|value| *value == PartitionValue::MaxValue)
            {
                return Err(PartitionError::MaxValueNotLast);
            }
            let mut combined = existing.definitions.clone();
            combined.extend(adding.definitions.clone());
            check_range_partition_values(&combined)
        }
        PartitionType::List => {
            let mut combined = existing.definitions.clone();
            combined.extend(adding.definitions.clone());
            check_list_partition_values(&combined)
        }
        PartitionType::Hash | PartitionType::Key => Ok(()),
        PartitionType::None => Err(PartitionError::UnsupportedType),
    }
}

/// 将新分区定义追加到表上，返回新增分区物理 ID。
pub fn add_table_partitions(
    table: &mut PartitionedTableInfo,
    adding: PartitionInfo,
) -> Result<Vec<i64>, PartitionError> {
    let existing = table
        .partition
        .as_mut()
        .ok_or(PartitionError::UnsupportedType)?;
    check_add_partition_value(existing, &adding)?;
    let ids = adding
        .definitions
        .iter()
        .map(|definition| definition.id)
        .collect();
    existing.adding_definitions = adding.definitions.clone();
    existing.definitions.extend(adding.definitions);
    existing.number = existing.definitions.len();
    existing.adding_definitions.clear();
    Ok(ids)
}

/// 解析待删除分区下标；禁止一次删光全部剩余分区。
pub fn check_drop_table_partition(
    info: &PartitionInfo,
    names: &[String],
) -> Result<Vec<usize>, PartitionError> {
    let requested: BTreeSet<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let found: Vec<usize> = info
        .definitions
        .iter()
        .enumerate()
        .filter(|(_, definition)| requested.contains(&definition.name.to_lowercase()))
        .map(|(index, _)| index)
        .collect();
    if found.len() != requested.len() {
        let missing = requested
            .into_iter()
            .find(|name| {
                !info
                    .definitions
                    .iter()
                    .any(|definition| definition.name.eq_ignore_ascii_case(name))
            })
            .unwrap_or_default();
        return Err(PartitionError::PartitionNotFound(missing));
    }
    if found.len() == info.definitions.len() {
        return Err(PartitionError::DropAllPartitions);
    }
    Ok(found)
}

/// 按名删除分区定义，并同步清理 TiFlash 可用 ID。
pub fn drop_table_partitions(
    table: &mut PartitionedTableInfo,
    names: &[String],
) -> Result<Vec<PartitionDefinition>, PartitionError> {
    let info = table
        .partition
        .as_mut()
        .ok_or(PartitionError::UnsupportedType)?;
    check_drop_table_partition(info, names)?;
    let names: BTreeSet<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let mut dropped = Vec::new();
    info.definitions.retain(|definition| {
        if names.contains(&definition.name.to_lowercase()) {
            dropped.push(definition.clone());
            false
        } else {
            true
        }
    });
    info.dropping_definitions = dropped.clone();
    info.number = info.definitions.len();
    remove_tiflash_available_partition_ids(
        table,
        &dropped
            .iter()
            .map(|definition| definition.id)
            .collect::<Vec<_>>(),
    );
    Ok(dropped)
}

/// 截断分区：用新物理 ID 替换旧 ID，返回 (旧定义, 新定义) 对。
pub fn truncate_table_partitions(
    table: &mut PartitionedTableInfo,
    old_ids: &[i64],
    new_ids: &[i64],
) -> Result<(Vec<PartitionDefinition>, Vec<PartitionDefinition>), PartitionError> {
    if old_ids.len() != new_ids.len() {
        return Err(PartitionError::IdCountMismatch);
    }
    let info = table
        .partition
        .as_mut()
        .ok_or(PartitionError::UnsupportedType)?;
    let mut old = Vec::new();
    let mut new = Vec::new();
    // Go replaceTruncatePartitions returns matching definitions in request order.
    for (old_id, new_id) in old_ids.iter().zip(new_ids) {
        if let Some(definition) = info.definitions.iter_mut().find(|d| d.id == *old_id) {
            old.push(definition.clone());
            definition.id = *new_id;
            new.push(definition.clone());
        }
    }
    // A queued request can outlive one or more of its physical partitions.
    if !old.is_empty() {
        let dropped: Vec<_> = old.iter().map(|def| def.id).collect();
        remove_tiflash_available_partition_ids(table, &dropped);
    }
    Ok((old, new))
}

/// 重组分区：删除指定分区并插入新定义，整体重新校验约束。
pub fn reorganize_partitions(
    table: &mut PartitionedTableInfo,
    dropped_names: &[String],
    adding: Vec<PartitionDefinition>,
) -> Result<(Vec<PartitionDefinition>, Vec<PartitionDefinition>), PartitionError> {
    let info = table
        .partition
        .as_mut()
        .ok_or(PartitionError::UnsupportedType)?;
    let drop_set: BTreeSet<String> = dropped_names
        .iter()
        .map(|name| name.to_lowercase())
        .collect();
    let dropped: Vec<PartitionDefinition> = info
        .definitions
        .iter()
        .filter(|definition| drop_set.contains(&definition.name.to_lowercase()))
        .cloned()
        .collect();
    if dropped.len() != drop_set.len() {
        return Err(PartitionError::PartitionNotFound(dropped_names.join(",")));
    }
    let remaining: Vec<PartitionDefinition> = info
        .definitions
        .iter()
        .filter(|definition| !drop_set.contains(&definition.name.to_lowercase()))
        .cloned()
        .collect();
    check_add_partition_name_unique(&remaining, &adding)?;
    // 先在候选定义上完整校验，再写回正式 definitions。
    let mut candidate = remaining;
    candidate.extend(adding.clone());
    let validation = PartitionInfo {
        definitions: candidate.clone(),
        ..info.clone()
    };
    check_partition_definition_constraints(&validation)?;
    info.dropping_definitions = dropped.clone();
    info.adding_definitions = adding.clone();
    info.definitions = candidate;
    info.number = info.definitions.len();
    info.dropping_definitions.clear();
    info.adding_definitions.clear();
    Ok((dropped, adding))
}

/// Preserve historical IDs carried by the exchanged physical data. Constraint
/// and foreign-key metadata stays with its logical table and is left unchanged.
/// Go fef9c4a64e: onExchangeTablePartition, before both metadata writes.
pub fn exchange_partition_max_ids(
    partitioned: &mut astersql_meta_model::TableInfo,
    standalone: &mut astersql_meta_model::TableInfo,
) {
    let original_column_id = partitioned.MaxColumnID;
    let original_index_id = partitioned.MaxIndexID;
    partitioned.MaxColumnID = original_column_id.max(standalone.MaxColumnID);
    partitioned.MaxIndexID = original_index_id.max(standalone.MaxIndexID);
    standalone.MaxColumnID = original_column_id;
    standalone.MaxIndexID = original_index_id;
}

/// 交换分区与普通表的物理 ID；需 schema 一致且行数据通过分区边界校验。
pub fn exchange_table_partition(
    partitioned: &mut PartitionedTableInfo,
    standalone: &mut PartitionedTableInfo,
    partition_name: &str,
    validate_records: impl Fn(i64, &PartitionDefinition) -> bool,
) -> Result<(), PartitionError> {
    check_exchange_partition_schema(partitioned, standalone)?;
    let info = partitioned
        .partition
        .as_mut()
        .ok_or(PartitionError::UnsupportedType)?;
    let definition = info
        .definitions
        .iter_mut()
        .find(|definition| definition.name.eq_ignore_ascii_case(partition_name))
        .ok_or_else(|| PartitionError::PartitionNotFound(partition_name.to_owned()))?;
    if definition.placement_policy.is_some()
        && definition.placement_policy
            != standalone
                .partition
                .as_ref()
                .and_then(|info| info.definitions.first())
                .and_then(|definition| definition.placement_policy.clone())
    {
        return Err(PartitionError::PlacementPolicyMismatch);
    }
    if !validate_records(standalone.id, definition) {
        return Err(PartitionError::ExchangeSchemaMismatch);
    }
    std::mem::swap(&mut definition.id, &mut standalone.id);
    Ok(())
}

/// 校验交换双方的列/索引结构兼容（普通表不得已有分区）。
pub fn check_exchange_partition_schema(
    partitioned: &PartitionedTableInfo,
    standalone: &PartitionedTableInfo,
) -> Result<(), PartitionError> {
    if standalone.partition.is_some()
        || partitioned.columns.len() != standalone.columns.len()
        || partitioned.indexes.len() != standalone.indexes.len()
    {
        return Err(PartitionError::ExchangeSchemaMismatch);
    }
    for (left, right) in partitioned.columns.iter().zip(&standalone.columns) {
        if !left.name.eq_ignore_ascii_case(&right.name)
            || left.column_type != right.column_type
            || left.generated != right.generated
            || left.stored != right.stored
        {
            return Err(PartitionError::ExchangeSchemaMismatch);
        }
    }
    for (left, right) in partitioned.indexes.iter().zip(&standalone.indexes) {
        if left.unique != right.unique
            || left.primary != right.primary
            || left.kind != right.kind
            || left.columns.len() != right.columns.len()
            || left
                .columns
                .iter()
                .zip(&right.columns)
                .any(|(left, right)| !left.name.eq_ignore_ascii_case(&right.name))
        {
            return Err(PartitionError::ExchangeSchemaMismatch);
        }
    }
    Ok(())
}

/// 检查新增分区的副本是否达到期望数量；返回 true 表示尚需等待。
pub fn check_partition_replica(
    replica_count: u64,
    adding: &[PartitionDefinition],
    available_replicas: &BTreeMap<i64, u64>,
) -> Result<bool, PartitionError> {
    if replica_count == 0 {
        return Ok(false);
    }
    for definition in adding {
        match available_replicas.get(&definition.id) {
            Some(count) if *count >= replica_count => {}
            Some(_) => return Ok(true),
            None => return Err(PartitionError::ReplicaUnavailable),
        }
    }
    Ok(false)
}

/// 判断 peer 列表中是否至少有一个 TiFlash 存储节点。
pub fn check_tiflash_peer_store_at_least_one(
    tiflash_store_ids: &BTreeSet<u64>,
    peer_store_ids: &[u64],
) -> bool {
    peer_store_ids
        .iter()
        .any(|store_id| tiflash_store_ids.contains(store_id))
}

/// 从「TiFlash 可用分区 ID」列表中移除指定 ID。
pub fn remove_tiflash_available_partition_ids(table: &mut PartitionedTableInfo, ids: &[i64]) {
    let ids: BTreeSet<i64> = ids.iter().copied().collect();
    table
        .tiflash_available_partition_ids
        .retain(|id| !ids.contains(id));
}

/// 校验分区列存在、不重复且类型允许作为分区键。
pub fn check_partition_columns(
    table: &PartitionedTableInfo,
    info: &PartitionInfo,
) -> Result<(), PartitionError> {
    let mut names = BTreeSet::new();
    for name in &info.columns {
        if !names.insert(name.to_lowercase()) {
            return Err(PartitionError::DuplicatePartitionColumn(name.clone()));
        }
        let column = table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| PartitionError::PartitionColumnNotFound(name.clone()))?;
        if !is_column_type_allowed_as_partitioning_column(info.partition_type, column) {
            return Err(PartitionError::InvalidPartitionColumnType(name.clone()));
        }
    }
    Ok(())
}

/// 按分区类型判断列类型是否可用作分区键（如 KEY 禁止 Blob/JSON 等）。
pub fn is_column_type_allowed_as_partitioning_column(
    partition_type: PartitionType,
    column: &ColumnInfo,
) -> bool {
    use crate::index::ColumnType;
    match partition_type {
        PartitionType::Key => !matches!(
            column.column_type,
            ColumnType::Blob | ColumnType::Text | ColumnType::Json | ColumnType::Vector
        ),
        PartitionType::Range | PartitionType::List if column.generated && !column.stored => false,
        PartitionType::Range | PartitionType::List => matches!(
            column.column_type,
            ColumnType::TinyInt
                | ColumnType::SmallInt
                | ColumnType::MediumInt
                | ColumnType::Int
                | ColumnType::BigInt
                | ColumnType::Date
                | ColumnType::DateTime
                | ColumnType::Timestamp
                | ColumnType::Char(_)
                | ColumnType::VarChar(_)
                | ColumnType::Binary(_)
                | ColumnType::VarBinary(_)
        ),
        PartitionType::Hash => matches!(
            column.column_type,
            ColumnType::TinyInt
                | ColumnType::SmallInt
                | ColumnType::MediumInt
                | ColumnType::Int
                | ColumnType::BigInt
                | ColumnType::Date
                | ColumnType::DateTime
                | ColumnType::Timestamp
                | ColumnType::Duration
                | ColumnType::Year
        ),
        PartitionType::None => true,
    }
}

/// 非全局唯一索引必须包含全部分区列（MySQL 分区表约束）。
pub fn check_partition_keys_constraints(
    table: &PartitionedTableInfo,
    info: &PartitionInfo,
) -> Result<(), PartitionError> {
    let partition_columns = extract_partition_columns(info, table)?;
    for index in &table.indexes {
        if index.unique && !index.global {
            let index_columns: BTreeSet<String> = index
                .columns
                .iter()
                .map(|column| column.name.to_lowercase())
                .collect();
            if partition_columns
                .iter()
                .any(|column| !index_columns.contains(&column.to_lowercase()))
            {
                return Err(PartitionError::UniqueKeyMissingPartitionColumns(
                    index.name.clone(),
                ));
            }
        }
    }
    Ok(())
}

/// 取出分区列：优先用显式 columns，否则从表达式中启发式解析标识符。
pub fn extract_partition_columns(
    info: &PartitionInfo,
    table: &PartitionedTableInfo,
) -> Result<Vec<String>, PartitionError> {
    if !info.columns.is_empty() {
        return Ok(info.columns.clone());
    }
    let expression = info.expression.to_lowercase();
    let mut result = Vec::new();
    for column in &table.columns {
        let name = column.name.to_lowercase();
        if expression
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .any(|token| token == name)
        {
            result.push(column.name.clone());
        }
    }
    if result.is_empty() && !expression.trim().is_empty() {
        return Err(PartitionError::InvalidExpression);
    }
    Ok(result)
}

/// 按等间隔生成 RANGE 分区定义（用于 INTERVAL 语法展开）。
pub fn generate_partition_definitions_from_interval(
    start: i64,
    end: i64,
    interval: i64,
    first_id: i64,
) -> Result<Vec<PartitionDefinition>, PartitionError> {
    if interval <= 0 || start >= end {
        return Err(PartitionError::WrongValues);
    }
    let mut definitions = Vec::new();
    let mut bound = start.saturating_add(interval);
    while bound < end {
        let index = definitions.len();
        definitions.push(PartitionDefinition {
            id: first_id.saturating_add(index as i64),
            name: format!("p{index}"),
            less_than: vec![PartitionValue::Int(bound)],
            ..PartitionDefinition::default()
        });
        if definitions.len() >= PARTITION_COUNT_LIMIT {
            return Err(PartitionError::TooManyPartitions);
        }
        let next = bound.saturating_add(interval);
        if next <= bound {
            return Err(PartitionError::WrongValues);
        }
        bound = next;
    }
    definitions.push(PartitionDefinition {
        id: first_id.saturating_add(definitions.len() as i64),
        name: format!("p{}", definitions.len()),
        less_than: vec![PartitionValue::Int(end)],
        ..PartitionDefinition::default()
    });
    Ok(definitions)
}

/// 拒绝含非确定性函数、子查询等非法分区表达式。
pub fn check_partition_expression_allowed(expression: &str) -> Result<(), PartitionError> {
    let lower = expression.to_lowercase();
    let forbidden = [
        "select",
        "rand(",
        "uuid(",
        "now(",
        "current_timestamp",
        "window",
        "over(",
        "@",
    ];
    if expression.trim().is_empty()
        || forbidden.iter().any(|token| lower.contains(token))
        || lower.contains("/")
    {
        return Err(PartitionError::InvalidExpression);
    }
    Ok(())
}

/// 为 RANGE 某分区构造 exchange validation 的违规行条件及绑定参数。
pub fn build_check_condition_for_range(
    info: &PartitionInfo,
    index: usize,
) -> Result<(String, Vec<PartitionValue>), PartitionError> {
    let definition = info
        .definitions
        .get(index)
        .ok_or_else(|| PartitionError::PartitionNotFound(index.to_string()))?;
    let expression = if info.columns.is_empty() {
        info.expression.clone()
    } else {
        format!("({})", info.columns.join(","))
    };
    let null_check = if info.columns.is_empty() {
        format!("{expression} IS NULL")
    } else {
        info.columns
            .iter()
            .map(|column| format!("{column} IS NULL"))
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    let upper_is_max = definition
        .less_than
        .iter()
        .all(|value| *value == PartitionValue::MaxValue);
    if index == 0 {
        if upper_is_max {
            Ok(("FALSE".to_owned(), Vec::new()))
        } else {
            Ok((
                format!(
                    "{expression} >= {}",
                    tuple_placeholders(&definition.less_than)
                ),
                definition.less_than.clone(),
            ))
        }
    } else {
        let lower_values = info.definitions[index - 1].less_than.clone();
        let lower = tuple_placeholders(&lower_values);
        let mut values = lower_values;
        if upper_is_max {
            Ok((format!("{expression} < {lower} OR {null_check}"), values))
        } else {
            let upper = tuple_placeholders(&definition.less_than);
            values.extend(definition.less_than.clone());
            Ok((
                format!("{expression} < {lower} OR {expression} >= {upper} OR {null_check}"),
                values,
            ))
        }
    }
}

/// 为 LIST 某分区构造 exchange validation 的 null-safe 违规行条件。
pub fn build_check_condition_for_list(
    info: &PartitionInfo,
    index: usize,
) -> Result<String, PartitionError> {
    let definition = info
        .definitions
        .get(index)
        .ok_or_else(|| PartitionError::PartitionNotFound(index.to_string()))?;
    if definition
        .in_values
        .iter()
        .any(|tuple| tuple == &[PartitionValue::Default])
    {
        let preceding: Vec<String> = info
            .definitions
            .iter()
            .take(index)
            .flat_map(|definition| &definition.in_values)
            .map(|tuple| list_tuple_match(info, tuple))
            .collect();
        return Ok(if preceding.is_empty() {
            "FALSE".to_owned()
        } else {
            preceding.join(" OR ")
        });
    }
    let matches = definition
        .in_values
        .iter()
        .map(|tuple| list_tuple_match(info, tuple))
        .collect::<Vec<_>>()
        .join(" OR ");
    Ok(format!("NOT ({matches})"))
}

fn list_tuple_match(info: &PartitionInfo, tuple: &[PartitionValue]) -> String {
    if info.columns.is_empty() {
        tuple
            .iter()
            .map(|value| format!("({}) <=> {}", info.expression, value.sql()))
            .collect::<Vec<_>>()
            .join(" AND ")
    } else {
        info.columns
            .iter()
            .zip(tuple)
            .map(|(column, value)| format!("`{}` <=> {}", column.replace('`', "``"), value.sql()))
            .collect::<Vec<_>>()
            .join(" AND ")
    }
}

/// 生成占位符元组字符串，如 `?` 或 `(?,?,?)`。
fn tuple_placeholders(values: &[PartitionValue]) -> String {
    if values.len() == 1 {
        "?".to_owned()
    } else {
        format!("({})", vec!["?"; values.len()].join(","))
    }
}

/// 将分区信息格式化为 CREATE TABLE 尾部的 PARTITION BY 子句。
pub fn append_partition_info(info: Option<&PartitionInfo>) -> String {
    let Some(info) = info else {
        return String::new();
    };
    // HASH/KEY 且全是默认名 pN、无注释/策略时，使用简写 PARTITIONS n 形式。
    let default_definitions = matches!(
        info.partition_type,
        PartitionType::Hash | PartitionType::Key
    ) && info.definitions.iter().enumerate().all(
        |(index, definition)| {
            definition.name == format!("p{index}")
                && definition.comment.is_empty()
                && definition.placement_policy.is_none()
        },
    );
    if default_definitions {
        return match info.partition_type {
            PartitionType::Hash => {
                format!(
                    "\nPARTITION BY HASH ({}) PARTITIONS {}",
                    info.expression, info.number
                )
            }
            PartitionType::Key => format!(
                "\nPARTITION BY KEY ({}) PARTITIONS {}",
                if info.empty_columns {
                    String::new()
                } else {
                    info.columns.join(",")
                },
                info.number
            ),
            _ => unreachable!(),
        };
    }
    let head = if !info.columns.is_empty() {
        let columns = if info.empty_columns {
            String::new()
        } else {
            info.columns.join(",")
        };
        match info.partition_type {
            PartitionType::Key => format!("\nPARTITION BY KEY ({columns})\n("),
            PartitionType::Range => format!("\nPARTITION BY RANGE COLUMNS({columns})\n("),
            PartitionType::List => format!("\nPARTITION BY LIST COLUMNS({columns})\n("),
            _ => format!("\nPARTITION BY {:?} ({columns})\n(", info.partition_type),
        }
    } else {
        format!(
            "\nPARTITION BY {} ({})\n(",
            partition_type_name(info.partition_type),
            info.expression
        )
    };
    format!("{head}{})", append_partition_definitions(info))
}

/// 逐个分区定义格式化为 `PARTITION \`name\` VALUES ...` 列表。
pub fn append_partition_definitions(info: &PartitionInfo) -> String {
    info.definitions
        .iter()
        .map(|definition| {
            let mut output = format!("PARTITION `{}`", definition.name.replace('`', "``"));
            match info.partition_type {
                PartitionType::Range => output.push_str(&format!(
                    " VALUES LESS THAN ({})",
                    definition
                        .less_than
                        .iter()
                        .map(PartitionValue::sql)
                        .collect::<Vec<_>>()
                        .join(",")
                )),
                PartitionType::List => {
                    if definition.in_values.is_empty()
                        || definition
                            .in_values
                            .iter()
                            .any(|tuple| tuple == &[PartitionValue::Default])
                    {
                        output.push_str(" DEFAULT");
                    } else {
                        let values = definition
                            .in_values
                            .iter()
                            .map(|tuple| {
                                if tuple.len() == 1 {
                                    tuple[0].sql()
                                } else {
                                    format!(
                                        "({})",
                                        tuple
                                            .iter()
                                            .map(PartitionValue::sql)
                                            .collect::<Vec<_>>()
                                            .join(",")
                                    )
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        output.push_str(&format!(" VALUES IN ({values})"));
                    }
                }
                _ => {}
            }
            if !definition.comment.is_empty() {
                output.push_str(&format!(
                    " COMMENT '{}'",
                    definition.comment.replace('\'', "''")
                ));
            }
            if let Some(policy) = &definition.placement_policy {
                output.push_str(&format!(
                    " /*T![placement] PLACEMENT POLICY=`{}` */",
                    policy.replace('`', "``")
                ));
            }
            output
        })
        .collect::<Vec<_>>()
        .join(",\n ")
}

/// 分区类型枚举转 SQL 关键字。
fn partition_type_name(partition_type: PartitionType) -> &'static str {
    match partition_type {
        PartitionType::None => "NONE",
        PartitionType::Range => "RANGE",
        PartitionType::List => "LIST",
        PartitionType::Hash => "HASH",
        PartitionType::Key => "KEY",
    }
}

/// 校验分区数量在 (0, PARTITION_COUNT_LIMIT] 内。
pub fn check_partition_count(count: usize) -> Result<(), PartitionError> {
    if count == 0 {
        Err(PartitionError::NoPartitions)
    } else if count > PARTITION_COUNT_LIMIT {
        Err(PartitionError::TooManyPartitions)
    } else {
        Ok(())
    }
}

/// 临时表禁止添加分区。
pub fn check_add_partition_on_temporary_mode(
    table: &PartitionedTableInfo,
) -> Result<(), PartitionError> {
    if table.temporary_type != TemporaryTableType::None {
        Err(PartitionError::TemporaryTablePartition)
    } else {
        Ok(())
    }
}

/// 收集表上全部分区物理 ID。
pub fn partition_ids(table: &PartitionedTableInfo) -> Vec<i64> {
    table.partition.as_ref().map_or_else(Vec::new, |info| {
        info.definitions
            .iter()
            .map(|definition| definition.id)
            .collect()
    })
}

/// 生成放置规则用的分区路径 ID（schema/table/partition 层级）。
pub fn partition_rule_ids(database: &str, table: &PartitionedTableInfo) -> Vec<String> {
    table.partition.as_ref().map_or_else(Vec::new, |info| {
        info.definitions
            .iter()
            .map(|definition| {
                format!(
                    "schema/{}/table/{}/partition/{}",
                    database.to_lowercase(),
                    table.name.to_lowercase(),
                    definition.name.to_lowercase()
                )
            })
            .collect()
    })
}

/// TRUNCATE TABLE 时为所有分区重新分配物理 ID，返回旧 ID 列表。
pub fn truncate_table_by_reassign_partition_ids(
    table: &mut PartitionedTableInfo,
    new_ids: &[i64],
) -> Result<Vec<i64>, PartitionError> {
    let info = table
        .partition
        .as_mut()
        .ok_or(PartitionError::UnsupportedType)?;
    if info.definitions.len() != new_ids.len() {
        return Err(PartitionError::IdCountMismatch);
    }
    let old = info
        .definitions
        .iter()
        .map(|definition| definition.id)
        .collect();
    for (definition, id) in info.definitions.iter_mut().zip(new_ids) {
        definition.id = *id;
    }
    Ok(old)
}

/// 字节序列转小写十六进制字符串。
fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// Execute one batch of Go reorgPartitionDataAndIndex's non-touched phase.
/// The caller supplies the existing worker transaction and its restored cursor;
/// this stage neither submits jobs nor copies or switches partition definitions.
pub fn backfill_non_touched_partition_indexes(
    context: &mut dyn crate::job_worker::JobExecutionContext,
    job: &astersql_meta_model::group_3::Job,
    table: &astersql_meta_model::TableInfo,
    reorg: &mut crate::reorg::ReorgInfo,
    batch_size: usize,
) -> Result<bool, String> {
    // There is work even if this is the last remaining partition. Do not use
    // successor lookup as the guard for processing the current partition.
    if reorg.physical_table_id == 0 {
        return Ok(true);
    }
    if reorg.job_id != job.id {
        return Err("partition index cursor belongs to a different DDL job".into());
    }
    if batch_size == 0 {
        return Err("partition index backfill batch size must be positive".into());
    }
    let partition = table
        .GetPartitionInfo()
        .ok_or("partition definitions missing")?;
    let indexes = reorg.element_ids();
    if indexes.is_empty()
        || indexes.iter().any(|id| {
            !table
                .Indices
                .iter()
                .any(|index| index.ID == *id && index.Global)
        })
    {
        return Err("non-touched partition backfill requires global index elements".into());
    }
    let result = context.backfill_prepared_indexes(crate::backfilling::IndexBackfillBatch {
        schema_id: job.schema_id,
        table_id: table.ID,
        index_ids: indexes,
        task: crate::backfilling::ReorgBackfillTask {
            job_id: job.id,
            physical_table_id: reorg.physical_table_id,
            start_key: reorg.start_key.clone(),
            end_key: reorg.end_key.clone(),
            priority: job.priority,
            ..Default::default()
        },
        batch_size,
        resource_group: job
            .reorg_meta
            .as_ref()
            .map(|m| m.ResourceGroupName.clone())
            .unwrap_or_default(),
        sql_mode: job.sql_mode as i64,
    })?;
    let mut next = reorg.clone();
    next.start_key = result.next_key;
    if result.done {
        next.physical_table_id =
            crate::index::next_recreated_index_partition_id(reorg.physical_table_id, partition);
        if next.physical_table_id != 0 {
            let prefix = astersql_tablecodec::GenTableRecordPrefix(next.physical_table_id);
            next.start_key = prefix.0.clone();
            next.end_key = prefix.PrefixNext().0;
        }
    }
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    context.query(&format!(
        "UPDATE mysql.tidb_ddl_reorg SET ele_id={},ele_type=X'{}',start_key=X'{}',end_key=X'{}',physical_id={} WHERE job_id={}",
        next.element.id, hex(&next.element.element_type), hex(&next.start_key),
        hex(&next.end_key), next.physical_table_id, job.id,
    ), "update_handle")?;
    // Failed index writes or checkpoint updates must leave the old cursor for
    // the worker's rollback/retry. Both writes use the same owner transaction.
    *reorg = next;
    Ok(reorg.physical_table_id == 0)
}

/// Resume cancellation of a persisted reorganization/partitioning job. Each
/// returned version is committed with both table metadata and the durable job.
pub fn rollback_persisted_partition(
    context: &mut dyn crate::job_worker::JobExecutionContext,
    job: &mut astersql_meta_model::group_3::Job,
) -> Result<i64, String> {
    use astersql_meta_model::SchemaState as S;
    use astersql_meta_model::group_2::{JobArgsCompat, TablePartitionArgs};
    use astersql_meta_model::group_3::JobState;
    if !matches!(job.state, JobState::Cancelling | JobState::Rollingback) {
        return Err("partition rollback requires a cancelling or rolling-back job".into());
    }
    // Go refuses cancellation once destruction of old indexes has started.
    if job.state == JobState::Cancelling && job.schema_state == S::Public {
        job.state = JobState::Running;
        return Ok(0);
    }
    let mut raw: serde_json::Value =
        serde_json::from_slice(&job.raw_args).map_err(|e| e.to_string())?;
    if (job.version == astersql_meta_model::group_3::JobVersion::V1 && raw.get(0).is_none())
        || (job.version != astersql_meta_model::group_3::JobVersion::V1 && !raw.is_object())
    {
        return Err("invalid partition rollback arguments".into());
    }
    let part_info = if job.version == astersql_meta_model::group_3::JobVersion::V1 {
        raw.get(1)
    } else {
        raw.get("part_info")
    };
    let part_info: astersql_meta_model::PartitionInfo = part_info
        .filter(|v| !v.is_null())
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let mut args = TablePartitionArgs::default();
    let names = if job.version == astersql_meta_model::group_3::JobVersion::V1 {
        raw.get(0)
    } else {
        raw.get("part_names")
    };
    args.PartNames = names
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let converting = job.state == JobState::Cancelling;
    let mut version = 0;
    let mut finished = None;
    let mut bundles = Vec::new();
    context.with_transaction(&mut |txn| {
        let mut meta = astersql_meta::TransactionMutator::new(txn);
        let mut table = crate::persistent_actions::public_table(&meta, job)?;
        if converting && job.schema_state == S::None {
            job.state = JobState::Cancelled;
            return Ok(Vec::new());
        }
        if converting {
            args.PartNames = table
                .Partition
                .as_ref()
                .ok_or("partition metadata missing")?
                .AddingDefinitions
                .iter()
                .map(|d| d.Name.L.clone())
                .collect();
            crate::rollingback::convert_partition_metadata_to_rollback(&mut table, job)?;
            job.error = Some("[ddl:8214]Cancelled DDL job".into());
            job.error_count += 1;
            // Preserve complete incoming PartInfo, including NewTableID and
            // partition expressions absent from the legacy argument adapter.
            if job.version == astersql_meta_model::group_3::JobVersion::V1 {
                raw[0] = serde_json::json!(args.PartNames);
            } else {
                raw["part_names"] = serde_json::json!(args.PartNames);
            }
            job.raw_args = serde_json::to_vec(&raw).map_err(|e| e.to_string())?;
            job.args.clear();
        } else {
            let mut stop_writes = false;
            for index in &mut table.Indices {
                if index.State == S::WriteOnly {
                    index.State = S::DeleteOnly;
                    stop_writes = true;
                }
            }
            if !stop_writes {
                let pi = table
                    .Partition
                    .as_mut()
                    .ok_or("partition metadata missing")?;
                pi.DroppingDefinitions.clear();
                args.OldPhysicalTblIDs = pi.AddingDefinitions.iter().map(|d| d.ID).collect();
                pi.AddingDefinitions.clear();
                if part_info.Type != astersql_meta_model::ast::PartitionTypeNone
                    && part_info.NewTableID != 0
                {
                    args.OldPhysicalTblIDs.push(part_info.NewTableID);
                }
                let remove_partition = part_info.Type
                    != astersql_meta_model::ast::PartitionTypeNone
                    && (pi.Type == astersql_meta_model::ast::PartitionTypeNone
                        || pi.DDLType == astersql_meta_model::ast::PartitionTypeNone);
                let removed: Vec<_> = table
                    .Indices
                    .iter()
                    .filter(|i| i.State == S::DeleteOnly)
                    .map(|i| i.ID)
                    .collect();
                for index_id in removed {
                    // Go rollbackLikeDropPartition removes one index at a time so
                    // the next cleanup observes the current flags and offsets.
                    args.OldGlobalIndexes
                        .extend(remove_partition_indexes(&mut table, &[index_id]));
                }
                if remove_partition {
                    table.Partition = None;
                } else if let Some(pi) = &mut table.Partition {
                    pi.ClearReorgIntermediateInfo();
                }
                let projected = serde_json::from_value(
                    serde_json::to_value(&table).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                bundles = astersql_ddl_placement::NewFullTableBundles(
                    &crate::persistent_create_table::Policies(&meta),
                    &projected,
                )
                .map_err(|e| e.to_string())?;
                finished = Some(table.clone());
            }
        }
        version = meta.gen_schema_version()?;
        meta.set_table_schema_diff(job, version)?;
        meta.update_table(job.schema_id, &mut table)?;
        Ok(Vec::new())
    })?;
    if let Some(table) = finished {
        // External side effects are retryable. Do not mark the job terminal
        // until they succeed; the normal worker rolls the metadata stage back
        // if PD rejects label or placement updates.
        context.rollback_partition_labels(&job.schema_name, &table, &args.PartNames)?;
        context.put_create_table_bundles(&bundles)?;
        job.finish_table_job(
            JobState::RollbackDone,
            S::None,
            version,
            std::sync::Arc::new(table),
        );
        job.FillFinishedArgs(args);
        job.encode(true).map_err(|e| e.to_string())?;
    }
    Ok(version)
}

/// Whether a durable reorganization can resume its final metadata publication.
/// Earlier online phases are owned by the reorganization executor; admitting a
/// Public job here must not advertise support for starting an unfinished action.
pub fn can_finish_persisted_partition(job: &astersql_meta_model::group_3::Job) -> bool {
    use astersql_meta_model::group_3::*;
    matches!(
        job.tp,
        ACTION_REORGANIZE_PARTITION | ACTION_ALTER_TABLE_PARTITIONING | ACTION_REMOVE_PARTITIONING
    ) && job.schema_state == astersql_meta_model::SchemaState::Public
        && matches!(job.state, JobState::Running | JobState::Cancelling)
}

/// Go removePartitionIndexes: clean only the explicitly selected indexes.
///
/// Keep every selected index in `table.Indices` during the flag/hidden-column
/// pass so same-name replacement indexes and shared expression columns remain
/// visible. Re-fetching by ID after each compaction observes repaired offsets.
pub(crate) fn remove_partition_indexes(
    table: &mut astersql_meta_model::TableInfo,
    index_ids: &[i64],
) -> Vec<astersql_meta_model::group_2::TableIDIndexID> {
    for index_id in index_ids {
        let Some(index) = table
            .Indices
            .iter()
            .find(|index| index.ID == *index_id)
            .cloned()
        else {
            continue;
        };
        crate::index::drop_model_index_column_flag(table, &index);
        crate::index::remove_model_dependent_hidden_columns(table, &index);
        // Go MoveColumnInfo repairs every IndexInfo, including the index that
        // owns a hidden column moved past the retained column slice. The Rust
        // helper intentionally skips that soon-to-be-removed index, so repair
        // its live offsets here before the next selected index is inspected.
        let retained_offsets: Vec<_> = table
            .Columns
            .iter()
            .map(|column| (column.Name.L.clone(), column.Offset))
            .collect();
        let removed_offset = table.Columns.len() as isize;
        if let Some(selected) = table
            .Indices
            .iter_mut()
            .find(|candidate| candidate.ID == *index_id)
        {
            for column in &mut selected.Columns {
                column.Offset = retained_offsets
                    .iter()
                    .find(|(name, _)| *name == column.Name.L)
                    .map(|(_, offset)| *offset)
                    .unwrap_or(removed_offset);
            }
        }
    }

    let mut cleanup = Vec::new();
    for index_id in index_ids {
        let Some(index) = table
            .Indices
            .iter()
            .find(|index| index.ID == *index_id)
            .cloned()
        else {
            continue;
        };
        table.Indices.retain(|candidate| candidate.ID != index.ID);
        if index.Global {
            cleanup.push(astersql_meta_model::group_2::TableIDIndexID {
                TableID: table.ID,
                IndexID: index.ID,
            });
        }
    }
    cleanup
}

/// Go removeReplacedPartitionIndexes: select retired indexes, transition them
/// to None, and retain old table/index IDs for delete-range GC.
pub fn remove_replaced_partition_indexes(
    table: &mut astersql_meta_model::TableInfo,
    args: &mut astersql_meta_model::group_2::TablePartitionArgs,
) {
    use astersql_meta_model::SchemaState;
    let removed: Vec<_> = table
        .Indices
        .iter()
        .filter(|i| i.State == SchemaState::DeleteOnly)
        .map(|i| i.ID)
        .collect();
    for index_id in &removed {
        if let Some(index) = table.Indices.iter_mut().find(|index| index.ID == *index_id) {
            index.State = SchemaState::None;
        }
    }
    args.OldGlobalIndexes
        .extend(remove_partition_indexes(table, &removed));
}

/// Go finishReorganizePartition. All metadata and the notification use the
/// caller's active transaction. Keep the incoming job unchanged on failure so
/// retry resumes Public with the original definitions and cleanup arguments.
pub fn finish_persisted_partition(
    context: &mut dyn crate::job_worker::JobExecutionContext,
    job: &mut astersql_meta_model::group_3::Job,
) -> Result<i64, String> {
    use astersql_meta_model::{
        SchemaState as S,
        group_2::{JobArgsCompat, TablePartitionArgs},
        group_3::*,
    };
    if !can_finish_persisted_partition(job) {
        return Err("partition finalization requires a Public reorganization job".into());
    }
    let raw: serde_json::Value =
        serde_json::from_slice(&job.raw_args).map_err(|e| e.to_string())?;
    let value = if job.version == JobVersion::V1 {
        raw.get(1)
    } else {
        raw.get("part_info")
    }
    .ok_or("partition finalization arguments missing")?;
    let requested: astersql_meta_model::PartitionInfo =
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    let mut table = None;
    context.with_transaction(&mut |txn| {
        table = Some(crate::persistent_actions::public_table(
            &astersql_meta::TransactionMutator::new(txn),
            job,
        )?);
        Ok(Vec::new())
    })?;
    let mut table = table.ok_or("partition finalization table missing")?;
    let pi = table
        .Partition
        .as_mut()
        .ok_or("partition metadata missing")?;
    let added = astersql_meta_model::PartitionInfo {
        Definitions: pi.AddingDefinitions.clone(),
        ..Default::default()
    };
    let dropped = astersql_meta_model::PartitionInfo {
        Definitions: pi.DroppingDefinitions.clone(),
        ..Default::default()
    };
    let mut args = TablePartitionArgs::default();
    args.OldPhysicalTblIDs = dropped.Definitions.iter().map(|d| d.ID).collect();
    args.NewPartitionIDs = requested.Definitions.iter().map(|d| d.ID).collect();
    pi.DroppingDefinitions.clear();
    pi.AddingDefinitions.clear();
    pi.DDLState = S::None;
    pi.DDLAction = 0;
    pi.OriginalPartitionIDsOrder.clear();
    remove_replaced_partition_indexes(&mut table, &mut args);
    let old_table_id = table.ID;
    let replacing_table = job.tp != ACTION_REORGANIZE_PARTITION;
    if replacing_table {
        if requested.NewTableID == 0 || args.OldPhysicalTblIDs.is_empty() {
            return Err("partition replacement IDs missing".into());
        }
        table.ID = requested.NewTableID;
        crate::persistent_masking_actions::update_policy_table_id(context, old_table_id, table.ID)?;
        if args.OldPhysicalTblIDs.first() != Some(&old_table_id) {
            args.OldPhysicalTblIDs.push(old_table_id);
        }
        if job.tp == ACTION_REMOVE_PARTITIONING {
            table.Partition = None;
        } else {
            table
                .Partition
                .as_mut()
                .unwrap()
                .ClearReorgIntermediateInfo();
        }
    }
    let mut bundles = Vec::new();
    context.with_transaction(&mut |txn| {
        if replacing_table {
            // Go recreates the table, with persisted counters, before applying
            // final placement. None of these writes commit independently.
            let hash = format!("DB:{}", job.schema_id);
            let mut counters = Vec::new();
            for prefix in ["TID", "IID", "TARID"] {
                let key = astersql_meta::transaction_meta_hash_key(
                    hash.as_bytes(),
                    format!("{prefix}:{old_table_id}").as_bytes(),
                );
                let value = match txn.Get(&astersql_kv::Context::default(), key, &[]) {
                    Ok(entry) => entry.Value,
                    Err(e) if astersql_kv::IsErrNotFound(&e) => b"0".to_vec(),
                    Err(e) => return Err(e.to_string()),
                };
                counters.push((prefix, value));
            }
            astersql_meta::TransactionMutator::new(txn)
                .drop_table_and_auto_ids(job.schema_id, old_table_id)?;
            for (prefix, value) in counters {
                txn.Set(
                    astersql_meta::transaction_meta_hash_key(
                        hash.as_bytes(),
                        format!("{prefix}:{}", table.ID).as_bytes(),
                    ),
                    value,
                )
                .map_err(|e| e.to_string())?;
            }
            astersql_meta::TransactionMutator::new(txn).create_table(job.schema_id, &table)?;
        }
        let meta = astersql_meta::TransactionMutator::new(txn);
        let projected =
            serde_json::from_value(serde_json::to_value(&table).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        bundles = astersql_ddl_placement::NewFullTableBundles(
            &crate::persistent_create_table::Policies(&meta),
            &projected,
        )
        .map_err(|e| e.to_string())?;
        Ok(Vec::new())
    })?;
    context.put_create_table_bundles(&bundles)?;
    let mut next =
        Job::decode(&job.encode(false).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    next.multi_schema_info = job.multi_schema_info.clone();
    next.schema_state = S::None;
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        let mut meta = astersql_meta::TransactionMutator::new(txn);
        version =
            crate::persistent_actions::update_version_and_table(&mut meta, &next, &mut table)?;
        // The final step must carry the paired physical IDs used by follower
        // InfoSchema and placement reloads, including zero padding (Go
        // SetSchemaDiffForReorganizePartition/SetSchemaDiffForPartitionModify).
        let affected: Vec<_> = if args.NewPartitionIDs.is_empty() {
            Vec::new()
        } else {
            (0..args.OldPhysicalTblIDs.len().max(args.NewPartitionIDs.len()))
                .map(|i| {
                    serde_json::json!({
                        "schema_id": 0, "old_schema_id": 0,
                        "table_id": args.NewPartitionIDs.get(i).copied().unwrap_or(0),
                        "old_table_id": args.OldPhysicalTblIDs.get(i).copied().unwrap_or(0),
                    })
                })
                .collect()
        };
        let diff = serde_json::json!({"version":version,"type":job.tp,"schema_id":job.schema_id,
            "table_id":table.ID,"old_table_id":if replacing_table {old_table_id} else {0},
            "old_schema_id":0,"regenerate_schema_map":false,"affected_options":affected});
        if version > 0 {
            txn.Set(
                astersql_meta::transaction_meta_string_key(format!("Diff:{version}").as_bytes()),
                serde_json::to_vec(&diff).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(Vec::new())
    })?;
    let event = match job.tp {
        ACTION_REORGANIZE_PARTITION => astersql_ddl_notifier::NewReorganizePartitionEvent(
            Some(Box::new(table.clone())),
            Some(Box::new(added)),
            Some(Box::new(dropped)),
        ),
        ACTION_ALTER_TABLE_PARTITIONING => astersql_ddl_notifier::NewAddPartitioningEvent(
            old_table_id,
            Some(Box::new(table.clone())),
            Some(Box::new(added)),
        ),
        ACTION_REMOVE_PARTITIONING => astersql_ddl_notifier::NewRemovePartitioningEvent(
            old_table_id,
            Some(Box::new(table.clone())),
            Some(Box::new(dropped)),
        ),
        _ => unreachable!(),
    };
    crate::persistent_actions::async_notify_event(context, &next, -1, event)?;
    next.finish_table_job(JobState::Done, S::None, version, std::sync::Arc::new(table));
    // V2 finished args retain the original PartNames and complete canonical
    // PartInfo. The compatibility adapter's smaller model must not erase them.
    let mut finished_raw = raw;
    if next.version != JobVersion::V1 {
        finished_raw["old_physical_tbl_ids"] =
            serde_json::to_value(&args.OldPhysicalTblIDs).map_err(|e| e.to_string())?;
        if args.OldGlobalIndexes.is_empty() {
            finished_raw
                .as_object_mut()
                .unwrap()
                .remove("old_global_indexes");
        } else {
            finished_raw["old_global_indexes"] =
                serde_json::to_value(&args.OldGlobalIndexes).map_err(|e| e.to_string())?;
        }
    }
    next.FillFinishedArgs(args);
    next.encode(true).map_err(|e| e.to_string())?;
    if next.version != JobVersion::V1 {
        next.raw_args = serde_json::to_vec(&finished_raw).map_err(|e| e.to_string())?;
        next.args.clear();
    }
    *job = next;
    Ok(version)
}

pub const ERR_FOREIGN_KEY_ON_PARTITIONED: &str =
    "[schema:1506]Foreign key clause is not yet supported in conjunction with partitioning";

/// The ALTER TABLE ... PARTITION BY check in Go validateReorganizePartition.
/// Read incoming references from the same catalog snapshot as the target.
pub fn validate_partitioning_foreign_keys<'a>(
    schema: &str,
    table: &astersql_meta_model::TableInfo,
    tables: impl IntoIterator<Item = (&'a str, &'a astersql_meta_model::TableInfo)>,
) -> Result<(), &'static str> {
    if table
        .ForeignKeys
        .iter()
        .any(|fk| fk.Version >= astersql_meta_model::FKVersion1)
    {
        return Err(ERR_FOREIGN_KEY_ON_PARTITIONED);
    }
    for (child_schema, child) in tables {
        for fk in &child.ForeignKeys {
            if let Some((parent_schema, parent)) =
                crate::foreign_key::enforced_foreign_key_parent(child_schema, fk)
                && parent_schema.eq_ignore_ascii_case(schema)
                && parent == table.Name.L
            {
                return Err(ERR_FOREIGN_KEY_ON_PARTITIONED);
            }
        }
    }
    Ok(())
}

/// Stage the checked replacement definitions without removing the originals.
/// Go prepareReorganizePartition collects dropping definitions in table order,
/// even when a LIST request names nonadjacent partitions in a different order.
/// Schema/type/value validation and external placement changes belong to the
/// caller; this helper does not publish a schema version or pretend to backfill.
pub fn stage_reorganize_partition_definitions(
    table: &mut astersql_meta_model::TableInfo,
    names: &[String],
    requested: &astersql_meta_model::PartitionInfo,
) -> Result<(), String> {
    let partition = table
        .Partition
        .as_mut()
        .ok_or("partition metadata missing")?;
    let names: BTreeSet<_> = names.iter().map(|name| name.to_lowercase()).collect();
    let dropped: Vec<_> = partition
        .Definitions
        .iter()
        .filter(|d| names.contains(&d.Name.L))
        .cloned()
        .collect();
    if names.is_empty() || dropped.len() != names.len() {
        return Err("unknown partition in reorganization".into());
    }
    partition.NewTableID = requested.NewTableID;
    partition.DDLType = requested.Type;
    partition.DDLExpr = requested.Expr.clone();
    partition.DDLColumns = requested.Columns.clone();
    partition.AddingDefinitions = requested.Definitions.clone();
    partition.DroppingDefinitions = dropped;
    Ok(())
}

/// Shared metadata update failure injection for the real partition transaction.
/// Keep this before publication so the caller must propagate the update error.
pub fn check_partition_metadata_update() -> Result<(), String> {
    if astersql_testkit_testfailpoint::eval_bool(
        "github.com/pingcap/tidb/pkg/ddl/mockUpdateVersionAndTableInfoErr",
    ) {
        return Err("mock update version and tableInfo error".into());
    }
    Ok(())
}

/// Reset a private copy because the same PD rules and IDs feed partition patches.
pub fn build_table_label_rule(
    codec: astersql_ddl_label::tikv::Codec,
    schema: &str,
    table: &str,
    ids: &[i64],
    rules: &std::collections::HashMap<String, astersql_ddl_label::Rule>,
) -> Option<Box<astersql_ddl_label::Rule>> {
    let id =
        astersql_ddl_label::NewRuleID(codec.clone(), schema.into(), table.into(), String::new());
    let mut rule = rules.get(&id)?.Clone();
    rule.Reset(
        codec,
        schema.into(),
        table.into(),
        String::new(),
        ids.to_vec(),
    );
    Some(rule)
}

/// Compute the complete post-truncate view without publishing replacement IDs.
/// Queued IDs can be stale, so keep unmatched definitions and omit stale pairs.
fn truncate_partition_target(
    original: &astersql_meta_model::TableInfo,
    args: &astersql_meta_model::group_2::TruncateTableArgs,
) -> Result<(astersql_meta_model::TableInfo, Vec<i64>), String> {
    if args.OldPartitionIDs.len() != args.NewPartitionIDs.len() {
        return Err("truncate partition ID count mismatch".into());
    }
    let mut post = original.clone();
    let pi = post
        .Partition
        .as_mut()
        .ok_or("partition metadata missing")?;
    let mut replacements = Vec::new();
    for (&old, &new) in args.OldPartitionIDs.iter().zip(&args.NewPartitionIDs) {
        if let Some(def) = pi.Definitions.iter_mut().find(|d| d.ID == old) {
            def.ID = new;
            replacements.push(new);
        }
    }
    Ok((post, replacements))
}

/// The direct partition path has a single metadata commit. Keep its rollback
/// scope strictly before that boundary, including a lost PD create response.
pub fn prepare_truncate_partitions<T>(
    original: &astersql_meta_model::TableInfo,
    args: &mut astersql_meta_model::group_2::TruncateTableArgs,
    create: impl FnOnce(&astersql_meta_model::TableInfo) -> Result<(), String>,
    publish: impl FnOnce() -> Result<T, String>,
    rollback: impl FnOnce(&astersql_meta_model::TableInfo) -> Result<(), String>,
) -> Result<T, String> {
    let (post, replacements) = truncate_partition_target(original, args)?;
    let result = if original.Affinity.is_some() && !args.AffinityGroupsPrepared {
        create(&post).map(|_| args.AffinityGroupsPrepared = true)
    } else {
        Ok(())
    }
    .and_then(|_| publish());
    if result.is_err() {
        args.AffinityGroupsPrepared = false;
        if !replacements.is_empty()
            && original
                .Affinity
                .as_ref()
                .is_some_and(|a| a.Level == "partition")
            && let Err(error) = rollback(&crate::affinity::affinity_target(
                original,
                original.ID,
                &replacements,
            ))
        {
            eprintln!(
                "failed to remove replacement partition groups for {}: {error}",
                original.ID
            );
        }
    }
    result
}

/// Once visible, a transient create error can only retry finalization. Never
/// compensate by deleting a group referenced by the published metadata.
pub fn finish_truncate_partitions(
    current: &astersql_meta_model::TableInfo,
    args: &astersql_meta_model::group_2::TruncateTableArgs,
    stopped: impl Fn() -> bool,
    mut create: impl FnMut(&astersql_meta_model::TableInfo) -> Result<(), String>,
    delete: impl FnOnce(&astersql_meta_model::TableInfo) -> Result<(), String>,
) -> Result<(), String> {
    if current.Affinity.is_none() {
        return Ok(());
    }
    // The direct path has no queued worker. Retry only this idempotent
    // operation while the session is live, never the ID replacement.
    while !args.AffinityGroupsPrepared
        && let Err(error) = create(current)
    {
        if stopped() {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if current
        .Affinity
        .as_ref()
        .is_some_and(|a| a.Level == "partition")
    {
        // Only remove groups whose replacements actually became visible.
        let live: BTreeSet<_> = current
            .GetPartitionInfo()
            .into_iter()
            .flat_map(|pi| pi.Definitions.iter().map(|d| d.ID))
            .collect();
        let old_ids: Vec<_> = args
            .OldPartitionIDs
            .iter()
            .zip(&args.NewPartitionIDs)
            .filter_map(|(&old, new)| (live.contains(new) && !live.contains(&old)).then_some(old))
            .collect();
        if old_ids.is_empty() {
            return Ok(());
        }
        let old = crate::affinity::affinity_target(current, current.ID, &old_ids);
        if let Err(error) = delete(&old) {
            eprintln!(
                "failed to remove old partition groups for {}: {error}",
                current.ID
            );
        }
    }
    Ok(())
}

/// Resume a queued affinity truncate at the owner boundary. New SQL requests
/// use the single-commit path above. Never restart ID allocation on takeover.
pub(crate) fn resume_truncate_partition(
    context: &mut dyn crate::job_worker::JobExecutionContext,
    job: &mut astersql_meta_model::group_3::Job,
) -> Result<i64, String> {
    use astersql_meta_model::{
        SchemaState as S,
        group_2::{GetTruncateTableArgs, JobArgsCompat, TruncateTableArgs},
        group_3::JobState,
    };
    let mut table = None;
    context.with_transaction(&mut |txn| {
        table = Some(crate::persistent_actions::public_table(
            &astersql_meta::TransactionMutator::new(txn),
            job,
        )?);
        Ok(Vec::new())
    })?;
    let mut table = table.ok_or("truncate partition table missing")?;
    if matches!(job.state, JobState::Cancelling | JobState::Rollingback) {
        let cause = job
            .error
            .clone()
            .unwrap_or_else(|| "[ddl:8214]Cancelled DDL job".into());
        return crate::rollingback::rollback_truncate_partition(context, job, &mut table, cause);
    }
    let mut args = GetTruncateTableArgs(job).map_err(|e| e.to_string())?;
    let pi = table
        .Partition
        .as_ref()
        .ok_or("partition metadata missing")?;
    // Do not publish IDs for jobs that need the separate online index or
    // placement executors. Those resources are owned by the direct SQL path.
    if table.Affinity.is_none()
        || table.Indices.iter().any(|i| i.Global)
        || (job.is_rollbackable()
            && (table.TiFlashReplica.is_some()
                || table.PlacementPolicyRef.is_some()
                || pi
                    .Definitions
                    .iter()
                    .any(|d| d.PlacementPolicyRef.is_some())))
    {
        return Err("queued truncate requires the full partition DDL executor".into());
    }
    let mut dropped = Vec::new();
    let mut added = Vec::new();
    match job.schema_state {
        S::Public | S::WriteOnly => {
            let (post, replacements) = truncate_partition_target(&table, &args)?;
            if job.schema_state == S::Public || !args.AffinityGroupsPrepared {
                if let Err(error) = context.create_table_affinity(&post) {
                    return crate::rollingback::rollback_truncate_partition(
                        context, job, &mut table, error,
                    );
                }
                args.AffinityGroupsPrepared = true;
                job.FillArgs(args.clone());
                job.encode(true).map_err(|e| e.to_string())?;
            }
            let pi = table.Partition.as_mut().unwrap();
            if job.schema_state == S::Public {
                pi.NewPartitionIDs = replacements;
                pi.DDLAction = job.tp;
                job.schema_state = S::WriteOnly;
            } else {
                pi.DroppingDefinitions = args
                    .OldPartitionIDs
                    .iter()
                    .filter_map(|id| pi.Definitions.iter().find(|d| d.ID == *id).cloned())
                    .collect();
                pi.Definitions = post.Partition.unwrap().Definitions;
                job.schema_state = S::DeleteOnly;
            }
            pi.DDLState = job.schema_state;
        }
        S::DeleteOnly => {
            job.schema_state = S::DeleteReorganization;
            table.Partition.as_mut().unwrap().DDLState = job.schema_state;
        }
        S::DeleteReorganization => {
            if !args.AffinityGroupsPrepared {
                context.create_table_affinity(&table)?;
            }
            let pi = table.Partition.as_mut().unwrap();
            dropped = std::mem::take(&mut pi.DroppingDefinitions);
            for old in &dropped {
                let mut new = old.clone();
                new.ID = args
                    .OldPartitionIDs
                    .iter()
                    .zip(&args.NewPartitionIDs)
                    .find_map(|(&id, &new)| (id == old.ID).then_some(new))
                    .ok_or("missing replacement partition ID")?;
                added.push(new);
            }
            pi.NewPartitionIDs.clear();
            pi.DDLAction = 0;
            pi.DDLState = S::None;
            if !dropped.is_empty()
                && table
                    .Affinity
                    .as_ref()
                    .is_some_and(|a| a.Level == "partition")
            {
                let ids = dropped.iter().map(|d| d.ID).collect::<Vec<_>>();
                if let Err(error) = context.delete_drop_table_affinity(
                    &crate::affinity::affinity_target(&table, table.ID, &ids),
                ) {
                    eprintln!(
                        "failed to remove old partition groups for {}: {error}",
                        table.ID
                    );
                }
            }
            job.schema_state = S::None;
        }
        state => return Err(format!("invalid truncate partition schema state {state:?}")),
    }
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        version = crate::persistent_actions::update_version_and_table(
            &mut astersql_meta::TransactionMutator::new(txn),
            job,
            &mut table,
        )?;
        if version > 0 && !dropped.is_empty() {
            let affected: Vec<_> = dropped
                .iter()
                .zip(&added)
                .map(|(old, new)| {
                    serde_json::json!({
                        "schema_id": 0, "old_schema_id": 0,
                        "table_id": new.ID, "old_table_id": old.ID,
                    })
                })
                .collect();
            let diff = serde_json::json!({
                "version": version, "type": job.tp, "schema_id": job.schema_id,
                "table_id": table.ID, "old_table_id": 0, "old_schema_id": 0,
                "regenerate_schema_map": false, "affected_options": affected,
            });
            txn.Set(
                astersql_meta::transaction_meta_string_key(format!("Diff:{version}").as_bytes()),
                serde_json::to_vec(&diff).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(Vec::new())
    })?;
    if job.schema_state == S::None {
        let finished = TruncateTableArgs {
            OldPartitionIDs: dropped.iter().map(|d| d.ID).collect(),
            ..Default::default()
        };
        let event = astersql_ddl_notifier::NewTruncatePartitionEvent(
            Some(Box::new(table.clone())),
            Some(Box::new(astersql_meta_model::PartitionInfo {
                Definitions: added,
                ..Default::default()
            })),
            Some(Box::new(astersql_meta_model::PartitionInfo {
                Definitions: dropped,
                ..Default::default()
            })),
        );
        crate::persistent_actions::async_notify_event(context, job, -1, event)?;
        job.finish_table_job(JobState::Done, S::None, version, std::sync::Arc::new(table));
        job.FillFinishedArgs(finished);
        job.encode(true).map_err(|e| e.to_string())?;
    }
    Ok(version)
}
