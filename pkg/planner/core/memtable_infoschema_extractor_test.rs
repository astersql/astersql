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

use std::sync::Arc;

use infoschema_dependency::{DBInfo, InfoSchema, NewInfoSchemaV2, Table, V2Data};
use model_dependency::{TableInfo, TempTableLocal};
use parser_ast_dependency::NewCIStr;

use super::memtable_infoschema_extractor::FindTableAndSchemaByName;

fn add_table(data: &V2Data, db: &DBInfo, id: i64, name: &str, local: bool) {
    let table = TableInfo {
        ID: id,
        DBID: db.id,
        Name: NewCIStr(name),
        TempTableType: if local {
            TempTableLocal
        } else {
            Default::default()
        },
        ..Default::default()
    };
    data.add(db, Table::from_model(table), 1);
}

#[test]
fn test_find_table_and_schema_by_name_commit_193e3a5() {
    let data = Arc::new(V2Data::new());
    let db_b = DBInfo {
        id: 2,
        name: infoschema_dependency::CiString::new("b"),
        tables: Vec::new(),
        table_name_2_id: Default::default(),
    };
    let db_a = DBInfo {
        id: 1,
        name: infoschema_dependency::CiString::new("a"),
        tables: Vec::new(),
        table_name_2_id: Default::default(),
    };
    data.addDB(1, db_a.clone());
    data.addDB(1, db_b.clone());
    add_table(&data, &db_a, 1, "z", false);
    add_table(&data, &db_a, 2, "local", true);
    add_table(&data, &db_b, 3, "a", false);
    let schema: Arc<dyn InfoSchema> = Arc::new(NewInfoSchemaV2(data, 1, 10));

    let (schemas, tables) = FindTableAndSchemaByName(
        infoschema_dependency::Background(),
        schema.as_ref(),
        &[NewCIStr("b"), NewCIStr("a")],
        &[NewCIStr("z"), NewCIStr("a"), NewCIStr("local")],
    )
    .unwrap();
    assert_eq!(
        schemas
            .iter()
            .map(|schema| schema.L.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(
        tables.iter().map(|table| table.ID).collect::<Vec<_>>(),
        [1, 3]
    );
}
