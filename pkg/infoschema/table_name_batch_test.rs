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

use std::any::Any;
use std::sync::Arc;
use std::time::Instant;

use crate::infoschema::SessionExtendedInfoSchema;
use crate::{
    CiString, ContextError, DBInfo, InfoSchema, NewInfoSchemaV2, RequestContext, Table, TableInfo,
    TableInfosByNames, V2Data,
};

fn db(id: i64, name: &str) -> DBInfo {
    DBInfo {
        id,
        name: CiString::new(name),
        tables: Vec::new(),
        read_only: false,
        table_name_2_id: Default::default(),
    }
}

fn table(id: i64, db_id: i64, name: &str) -> Table {
    Table::new(TableInfo {
        id,
        db_id,
        name: CiString::new(name),
        ..Default::default()
    })
}

struct Cancelled;

impl RequestContext for Cancelled {
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn is_done(&self) -> bool {
        true
    }
    fn error(&self) -> Option<ContextError> {
        Some(ContextError::Cancelled)
    }
    fn value(&self, _: &(dyn Any + Send + Sync)) -> Option<&(dyn Any + Send + Sync)> {
        None
    }
}

#[test]
fn TestTableInfosByNames() {
    let data = Arc::new(V2Data::new());
    let database = db(1, "batch_meta");
    data.addDB(1, database.clone());
    let mut names = Vec::new();
    for index in 0..130 {
        let name = CiString::new(format!("t{index}"));
        data.add(
            &database,
            table(1000 + index, database.id, &name.original),
            1,
        );
        names.push(name);
    }
    let schema = NewInfoSchemaV2(data, 1, 10);
    for name in names.iter().skip(1) {
        schema.EvictTable(&database.name, name);
    }
    let mut requested = names.clone();
    requested.push(CiString::new("missing"));

    let got = TableInfosByNames(crate::Background(), &schema, &database.name, &requested).unwrap();
    assert_eq!(got.len(), names.len());
    assert_eq!(got[0].id, 1000, "warm cache entries are returned first");
    assert!(schema.TableIsCached(1000));
    assert!(
        !schema.TableIsCached(1001),
        "batch metadata reads must not refill the shared table cache"
    );

    assert!(
        TableInfosByNames(&Cancelled, &schema, &database.name, &[])
            .unwrap()
            .is_empty()
    );
    assert!(
        TableInfosByNames(
            &Cancelled,
            &schema,
            &CiString::new("missing_schema"),
            &names,
        )
        .unwrap()
        .is_empty()
    );
    assert!(TableInfosByNames(&Cancelled, &schema, &database.name, &names).is_err());
}

#[test]
fn TestTableInfosByNamesMetadata() {
    let data = Arc::new(V2Data::new());
    let database = db(2, "metadata");
    data.addDB(1, database.clone());
    let model = astersql_meta_model::TableInfo {
        ID: 20,
        DBID: database.id,
        Name: astersql_parser_ast::NewCIStr("full_metadata"),
        Comment: "preserved".into(),
        ..Default::default()
    };
    data.add(&database, Table::from_model(model), 1);
    let schema = NewInfoSchemaV2(data, 1, 10);
    schema.EvictTable(&database.name, &CiString::new("full_metadata"));

    let got = TableInfosByNames(
        crate::Background(),
        &schema,
        &database.name,
        &[CiString::new("full_metadata")],
    )
    .unwrap();
    assert_eq!(got.len(), 1);
    let full = got[0]
        .model_meta
        .as_ref()
        .expect("complete metadata retained");
    assert_eq!(full.ID, 20);
    assert_eq!(full.DBID, database.id);
    assert_eq!(full.Comment, "preserved");
}

#[test]
fn TestTableInfosByNamesSessionOverrides() {
    let data = Arc::new(V2Data::new());
    let database = db(3, "session_override");
    data.addDB(1, database.clone());
    data.add(&database, table(1, database.id, "same"), 1);
    data.add(&database, table(2, database.id, "other"), 1);
    let base: Arc<dyn InfoSchema> = Arc::new(NewInfoSchemaV2(data, 1, 10));
    let mut session = SessionExtendedInfoSchema::new(base);
    session
        .temporary
        .AddTable(database.clone(), table(100, database.id, "same"))
        .unwrap();

    let got = TableInfosByNames(
        crate::Background(),
        &session,
        &database.name,
        &[
            CiString::new("same"),
            CiString::new("other"),
            CiString::new("missing"),
        ],
    )
    .unwrap();
    assert_eq!(
        got.iter().map(|table| table.id).collect::<Vec<_>>(),
        [100, 2]
    );
}
