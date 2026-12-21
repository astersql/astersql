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

// 统计信息的 JSON 导入和导出。

use std::collections::HashMap;

use crate::{Error, TableStats};

/// 谓词列使用信息：上次使用与上次 ANALYZE 时间。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PredicateColumn {
    /// 列 ID。
    pub id: i64,
    /// 上次出现在谓词中的时间。
    pub last_used_at: Option<String>,
    /// 上次 ANALYZE 该列的时间。
    pub last_analyzed_at: Option<String>,
}

/// 可导入/导出的整表统计 JSON 视图。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JsonTable {
    /// 库名。
    pub database_name: String,
    /// 表名。
    pub table_name: String,
    /// 表级统计主体。
    pub stats: TableStats,
    /// 谓词列使用列表。
    pub predicate_columns: Vec<PredicateColumn>,
    /// 仅保留旧统计文件的历史标记。
    pub is_historical_stats: bool,
}

/// 由内存 `TableStats` 与列使用 map 生成 `JsonTable`。
pub fn generate_json_table_from_stats(
    database_name: &str,
    table_name: &str,
    table: &TableStats,
    usage: &HashMap<i64, (Option<String>, Option<String>)>,
    mut check_cancelled: impl FnMut() -> Result<(), Error>,
) -> Result<JsonTable, Error> {
    // Go checks SQLKiller after every column and index conversion.
    // Go 在每个列/索引转换后检查 SQLKiller；此处同样按项回调取消检查。
    for _ in table.columns.values().chain(table.indices.values()) {
        check_cancelled()?;
    }
    Ok(JsonTable {
        database_name: database_name.into(),
        table_name: table_name.into(),
        stats: table.clone(),
        predicate_columns: {
            let mut predicate_columns = usage
                .iter()
                .map(|(id, (used, analyzed))| PredicateColumn {
                    id: *id,
                    last_used_at: used.clone(),
                    last_analyzed_at: analyzed.clone(),
                })
                .collect::<Vec<_>>();
            predicate_columns.sort_by_key(|column| column.id);
            predicate_columns
        },
        is_historical_stats: false,
    })
}

/// 从 `JsonTable` 还原 `TableStats`，并补齐旧版本缺失的 `stats_version`。
pub fn table_stats_from_json(physical_id: i64, json: &JsonTable) -> TableStats {
    let mut table = json.stats.clone();
    table.physical_id = physical_id;
    // v4.0 and older did not store StatsVer: data-bearing items become version 1.
    // v4.0 及更早不存 StatsVer：有 NDV/NULL 数据的项视为版本 1。
    for item in table.columns.values_mut().chain(table.indices.values_mut()) {
        if item.stats_version == 0 && (item.histogram.ndv > 0 || item.histogram.null_count > 0) {
            item.stats_version = 1;
        }
        table.stats_version = table.stats_version.max(item.stats_version);
    }
    table
}
