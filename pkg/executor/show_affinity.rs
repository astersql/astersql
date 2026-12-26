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

// `SHOW AFFINITY` 执行逻辑：汇总表/分区亲和组的 Region 放置状态。
//
// Affinity（亲和性）将一组 Region（键空间分片）绑定到指定 Store（存储节点），
// 便于就近计算或隔离工作负载。本模块按表级或分区级展开亲和组，再填充
// leader/voter、阶段与 Region 计数等展示列。

#![allow(non_snake_case)]

use std::collections::HashMap;

use astersql_parser_mysql::privs::{AllPrivMask, PrivilegeType};
use astersql_privilege::{Manager, RoleIdentity};

/// 亲和作用粒度：整表、分区，或其他未识别级别。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AffinityLevel {
    Table,
    Partition,
    Other,
}

/// 单个分区在亲和视图中的标识。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffinityPartition {
    pub id: i64,
    pub name: String,
}

/// 带亲和配置的表元信息（含分区列表与作用级别）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffinityTable {
    pub id: i64,
    pub name: String,
    pub lowercase_name: String,
    pub level: Option<AffinityLevel>,
    pub partitions: Vec<AffinityPartition>,
}

/// 同一库下若干带亲和配置的表。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffinitySchemaTables {
    pub database_name: String,
    pub tables: Vec<AffinityTable>,
}

/// 某个亲和组当前的放置状态快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffinityState {
    /// 亲和组当前 leader 所在 Store ID；0 表示尚无 leader。
    pub leader_store_id: u64,
    /// 参与投票的 Store ID 列表。
    pub voter_store_ids: Vec<u64>,
    /// 亲和推进阶段，如 pending / preparing / stable。
    pub phase: String,
    /// 组内 Region 总数。
    pub region_count: u64,
    /// 已满足亲和约束的 Region 数。
    pub affinity_region_count: u64,
}

/// `SHOW AFFINITY` 结果行中的单元格值。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShowAffinityValue {
    String(String),
    U64(u64),
    Null,
}

/// SHOW AFFINITY 只需要权限管理器的静态权限检查。
pub trait AffinityPrivilegeChecker {
    fn request_verification(
        &self,
        roles: &[RoleIdentity],
        db: &str,
        table: &str,
        column: &str,
        mask: PrivilegeType,
    ) -> bool;
}

impl AffinityPrivilegeChecker for dyn Manager + '_ {
    fn request_verification(
        &self,
        roles: &[RoleIdentity],
        db: &str,
        table: &str,
        column: &str,
        mask: PrivilegeType,
    ) -> bool {
        self.RequestVerification(roles, db, table, column, mask)
    }
}

/// 运行时边界：过滤条件、表清单、组状态查询与结果行写出。
pub trait ShowAffinityRuntime {
    type Context;
    type Error;
    type Checker: AffinityPrivilegeChecker + ?Sized;

    /// 会话未绑定权限管理器时返回 None。
    fn privilege_checker(&self) -> Option<&Self::Checker>;
    fn active_roles(&self) -> &[RoleIdentity];

    /// 精确表名过滤（非空时只匹配该表）。
    fn field_filter(&self) -> Option<String>;
    /// LIKE 模式是否匹配小写表名。
    fn field_pattern_matches(&self, lowercase_table_name: &str) -> bool;
    /// 本条 SHOW 绑定的快照，含 tidb_snapshot 选择的历史版本。
    fn statement_schema(&self) -> &dyn astersql_infoschema::InfoSchema;
    /// 表级亲和组 ID。
    fn table_group_id(&self, table_id: i64) -> String;
    /// 分区级亲和组 ID。
    fn partition_group_id(&self, table_id: i64, partition_id: i64) -> String;
    /// 批量拉取各亲和组的放置状态。
    fn group_states(
        &mut self,
        context: &mut Self::Context,
        group_ids: &[String],
    ) -> Result<HashMap<String, AffinityState>, Self::Error>;
    /// 追加一行展示结果。
    fn append_row(&mut self, row: Vec<ShowAffinityValue>);
}

/// 待查询状态的表/分区与亲和组对应关系。
struct TablePartitionInfo {
    database_name: String,
    table_name: String,
    partition_name: Option<String>,
    group_id: String,
}

/// 执行 `SHOW AFFINITY`：按过滤条件展开表/分区，再填充组状态列。
pub fn fetchShowAffinity<R: ShowAffinityRuntime>(
    runtime: &mut R,
    context: &mut R::Context,
) -> Result<(), R::Error> {
    let checker = runtime.privilege_checker();
    let active_roles = runtime.active_roles();
    let field_filter = runtime.field_filter().unwrap_or_default();
    let tables = runtime
        .statement_schema()
        .ListTablesWithSpecialAttribute(astersql_infoschema_context::AffinityAttribute);
    let mut infos = Vec::with_capacity(tables.len());
    for schema in tables {
        for table in schema.TableInfos {
            let Some(affinity) = &table.Affinity else {
                continue;
            };
            if let Some(checker) = checker
                && !checker.request_verification(
                    active_roles,
                    &schema.DBName.O,
                    &table.Name.O,
                    "",
                    AllPrivMask,
                )
            {
                continue;
            }
            if !field_filter.is_empty() && table.Name.L != field_filter {
                continue;
            }
            if !runtime.field_pattern_matches(&table.Name.L) {
                continue;
            }
            match affinity.Level.as_str() {
                "table" => infos.push(TablePartitionInfo {
                    database_name: schema.DBName.O.clone(),
                    table_name: table.Name.O.clone(),
                    partition_name: None,
                    group_id: runtime.table_group_id(table.ID),
                }),
                "partition" => {
                    for partition in table
                        .GetPartitionInfo()
                        .into_iter()
                        .flat_map(|p| &p.Definitions)
                    {
                        infos.push(TablePartitionInfo {
                            database_name: schema.DBName.O.clone(),
                            table_name: table.Name.O.clone(),
                            partition_name: Some(partition.Name.O.clone()),
                            group_id: runtime.partition_group_id(table.ID, partition.ID),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    let group_ids = infos
        .iter()
        .map(|info| info.group_id.clone())
        .collect::<Vec<_>>();
    let states = if group_ids.is_empty() {
        HashMap::new()
    } else {
        runtime.group_states(context, &group_ids)?
    };
    for info in infos {
        let (leader, voters, status, regions, affinity_regions) =
            if let Some(state) = states.get(&info.group_id) {
                let leader = (state.leader_store_id != 0)
                    .then_some(ShowAffinityValue::U64(state.leader_store_id))
                    .unwrap_or(ShowAffinityValue::Null);
                let voters = if state.voter_store_ids.is_empty() {
                    ShowAffinityValue::Null
                } else {
                    ShowAffinityValue::String(
                        state
                            .voter_store_ids
                            .iter()
                            .map(u64::to_string)
                            .collect::<Vec<_>>()
                            .join(","),
                    )
                };
                // 内部小写阶段名映射为展示用首字母大写文案。
                let phase = match state.phase.as_str() {
                    "pending" => "Pending",
                    "preparing" => "Preparing",
                    "stable" => "Stable",
                    other => other,
                };
                (
                    leader,
                    voters,
                    ShowAffinityValue::String(phase.to_owned()),
                    ShowAffinityValue::U64(state.region_count),
                    ShowAffinityValue::U64(state.affinity_region_count),
                )
            } else {
                (
                    ShowAffinityValue::Null,
                    ShowAffinityValue::Null,
                    ShowAffinityValue::Null,
                    ShowAffinityValue::Null,
                    ShowAffinityValue::Null,
                )
            };
        runtime.append_row(vec![
            ShowAffinityValue::String(info.database_name),
            ShowAffinityValue::String(info.table_name),
            info.partition_name
                .map(ShowAffinityValue::String)
                .unwrap_or(ShowAffinityValue::Null),
            leader,
            voters,
            status,
            regions,
            affinity_regions,
        ]);
    }
    Ok(())
}
