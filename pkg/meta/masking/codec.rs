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

use astersql_meta_model::{
    SchemaState,
    ast::NewCIStr,
    group_3::{MaskingPolicyInfo, MaskingPolicyStatusDisabled, MaskingPolicyStatusEnabled},
};

pub const SELECT_SQL: &str = "SELECT policy_id, policy_name, db_name, table_name, table_id, column_name, column_id, expression, status, masking_type, restrict_on, created_at, updated_at, created_by FROM mysql.tidb_masking_policy";
const OPS: [&str; 4] = [
    "INSERT_INTO_SELECT",
    "UPDATE_SELECT",
    "DELETE_SELECT",
    "CTAS",
];

pub fn restrict_string(bits: u8) -> String {
    if bits == 0 {
        return "NONE".into();
    }
    OPS.iter()
        .enumerate()
        .filter_map(|(i, s)| (bits & (1 << i) != 0).then_some(*s))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn decode(row: &[String]) -> Result<MaskingPolicyInfo, String> {
    if row.len() != 14 {
        return Err("invalid masking policy row length".into());
    }
    let status = match row[8].trim().to_uppercase().as_str() {
        "ENABLE" | "ENABLED" => MaskingPolicyStatusEnabled,
        "DISABLE" | "DISABLED" => MaskingPolicyStatusDisabled,
        _ => return Err(format!("unknown masking policy status: {}", row[8])),
    };
    let mut restrict = 0;
    for token in row[10].trim().to_uppercase().split(',') {
        if matches!(token.trim(), "" | "NONE") {
            continue;
        }
        let index = OPS
            .iter()
            .position(|op| *op == token.trim())
            .ok_or_else(|| format!("unknown masking policy restrict option: {token}"))?;
        restrict |= 1 << index;
    }
    let mut policy = MaskingPolicyInfo::default();
    for (value, target) in [
        (&row[11], &mut policy.CreatedAt),
        (&row[12], &mut policy.UpdatedAt),
    ] {
        if !value.is_empty() {
            *target = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
                .map_err(|e| e.to_string())?
                .and_utc();
        }
    }
    let id = |i: usize| row[i].parse::<i64>().map_err(|e| e.to_string());
    let kind = row[9].trim().to_uppercase();
    Ok(MaskingPolicyInfo {
        ID: id(0)?,
        Name: NewCIStr(&row[1]),
        DBName: NewCIStr(&row[2]),
        TableName: NewCIStr(&row[3]),
        TableID: id(4)?,
        ColumnName: NewCIStr(&row[5]),
        ColumnID: id(6)?,
        Expression: row[7].clone(),
        Status: status,
        MaskingType: match kind.as_str() {
            "MASK_FULL" | "MASK_PARTIAL" | "MASK_NULL" | "MASK_DATE" => kind,
            _ => "CUSTOM".into(),
        },
        RestrictOps: restrict,
        CreatedBy: row[13].clone(),
        State: SchemaState::Public,
        ..policy
    })
}

#[cfg(test)]
#[path = "codec_test.rs"]
mod tests;
