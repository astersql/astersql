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

use astersql_meta_model::{TableInfo, group_2::MViewRefreshSource};
use std::sync::Arc;

pub const TABLE: &str = "mysql.tidb_mview_fast_refresh_source_info";

pub fn resolve(
    id: i64,
    mut lookup: impl FnMut(i64) -> Result<Option<Arc<TableInfo>>, String>,
) -> Result<Vec<MViewRefreshSource>, String> {
    let target = lookup(id)?;
    let mv = target
        .as_ref()
        .and_then(|t| t.MaterializedView.as_ref())
        .ok_or_else(|| {
            format!("refresh materialized view: target {id} is missing from the computation schema")
        })?;
    let mut sources = Vec::with_capacity(mv.BaseTableIDs.len());
    for &base in &mv.BaseTableIDs {
        let table = lookup(base)?.ok_or_else(|| {
            format!(
                "refresh materialized view: source {base} is missing from the computation schema"
            )
        })?;
        sources.push(MViewRefreshSource {
            TableID: table.ID,
            MLogID: table.MaterializedViewBase.as_ref().map_or(0, |b| b.MLogID),
        });
    }
    if sources.is_empty() {
        return Err("refresh materialized view: source set is empty".into());
    }
    sources.sort_by_key(|s| s.TableID);
    Ok(sources)
}

pub fn log_ids(sources: &[MViewRefreshSource]) -> Vec<i64> {
    let mut ids: Vec<_> = sources.iter().map(|s| s.MLogID).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

// The caller supplies its own transaction. Only typed integer IDs enter SQL.
pub type Rows = Vec<Vec<String>>;
pub fn read(id: i64, query: impl FnOnce(&str) -> Result<Rows, String>) -> Result<Vec<i64>, String> {
    query(&format!(
        "SELECT MLOG_ID FROM {TABLE} WHERE MVIEW_ID={id} ORDER BY MLOG_ID"
    ))?
    .into_iter()
    .map(|r| {
        r.first()
            .ok_or("missing MLOG_ID")?
            .parse::<i64>()
            .map_err(|e| e.to_string())
    })
    .collect()
}
pub fn insert(
    id: i64,
    logs: &[i64],
    query: impl FnOnce(&str) -> Result<Rows, String>,
) -> Result<(), String> {
    if logs.is_empty() {
        return Ok(());
    }
    let values = logs
        .iter()
        .map(|log| format!("({id},{log})"))
        .collect::<Vec<_>>()
        .join(",");
    query(&format!(
        "INSERT INTO {TABLE} (MVIEW_ID,MLOG_ID) VALUES {values}"
    ))?;
    Ok(())
}
pub fn delete(
    ids: &[i64],
    mut query: impl FnMut(&str) -> Result<Rows, String>,
) -> Result<(), String> {
    for batch in ids.chunks(1000) {
        let ids = batch
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        query(&format!("DELETE FROM {TABLE} WHERE MVIEW_ID IN ({ids})"))?;
    }
    Ok(())
}
pub fn replace(
    id: i64,
    logs: &[i64],
    mut query: impl FnMut(&str) -> Result<Rows, String>,
) -> Result<(), String> {
    delete(&[id], &mut query)?;
    insert(id, logs, query)
}
