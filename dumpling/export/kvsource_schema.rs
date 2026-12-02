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

use astersql_meta_model::{DBInfo, TableInfo, group_3::PolicyInfo};
use astersql_parser_charset::charset::{GetCollationByName, GetDefaultCollation};

use crate::kvsource_metadata::Metadata;
use crate::{Result, errors_new, escapeString};

pub(super) fn create_database(database: &DBInfo) -> Result<String> {
    let mut sql = format!(
        "CREATE DATABASE IF NOT EXISTS `{}`",
        escapeString(&database.Name.O)
    );
    if !database.Charset.is_empty() {
        let default =
            GetDefaultCollation(&database.Charset).map_err(|err| errors_new(err.to_string()))?;
        sql.push_str(&format!(
            " /*!40100 DEFAULT CHARACTER SET {} ",
            database.Charset
        ));
        if !database.Collate.is_empty() && database.Collate != default {
            sql.push_str(&format!("COLLATE {} ", database.Collate));
        }
        sql.push_str("*/");
    } else if !database.Collate.is_empty() {
        let collation =
            GetCollationByName(&database.Collate).map_err(|err| errors_new(err.to_string()))?;
        sql.push_str(&format!(
            " /*!40100 DEFAULT CHARACTER SET {} ",
            collation.CharsetName
        ));
        if !collation.IsDefault {
            sql.push_str(&format!("COLLATE {} ", database.Collate));
        }
        sql.push_str("*/");
    }
    if let Some(placement) = &database.PlacementPolicyRef {
        sql.push_str(&format!(
            " /*T![placement] PLACEMENT POLICY=`{}` */",
            escapeString(&placement.Name.O)
        ));
    }
    Ok(sql)
}

pub(super) fn create_table(metadata: &Metadata, db: &DBInfo, table: &TableInfo) -> Result<String> {
    let (auto_inc, auto_rand) = metadata.auto_id(db.ID, table).map_err(|err| {
        errors_new(format!(
            "read auto ID bases for kv table {:?}: {err}",
            table.Name.O
        ))
    })?;
    let auto_inc = auto_inc
        .filter(|value| *value > 1)
        .map(|value| value as u64);
    astersql_session::runtime::ConcreteSession::render_show_create_table(
        &db.Name.O,
        table,
        false,
        auto_inc,
        auto_rand.filter(|value| *value > 1),
    )
    .map_err(|err| {
        errors_new(format!(
            "build schema for kv table {:?}: {err}",
            table.Name.O
        ))
    })
}

pub(super) fn create_policy(policy: &PolicyInfo) -> String {
    format!(
        "/*T![placement] CREATE PLACEMENT POLICY `{}` {} */",
        escapeString(&policy.Name.O),
        policy.PlacementSettings.String()
    )
}
