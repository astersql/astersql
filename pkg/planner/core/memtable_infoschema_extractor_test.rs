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
        read_only: false,
        table_name_2_id: Default::default(),
    };
    let db_a = DBInfo {
        id: 1,
        name: infoschema_dependency::CiString::new("a"),
        tables: Vec::new(),
        read_only: false,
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

#[test]
fn test_info_schema_ddl_job_id_extractor() {
    use crate::{InfoSchemaDDLExtractor, Predicate::*, PredicateValue::*};
    let ge = |n| Ge("job_id".into(), I64(n));
    let table = Eq("table_name".into(), String("t".into()));
    let mut ex = InfoSchemaDDLExtractor::default();
    for (predicates, min) in [
        (vec![ge(42)], 42),
        (vec![ge(42), ge(100), ge(50)], 100),
        (vec![ge(i64::MAX)], i64::MAX),
        (vec![Ge("JOB_ID".into(), U64(i64::MAX as u64))], i64::MAX),
        (vec![Ge("job_id".into(), U64(i64::MAX as u64 + 1))], 0),
        (vec![ge(-1)], 0),
        (vec![Gt("job_id".into(), I64(42))], 0),
        (vec![Le("job_id".into(), I64(42))], 0),
        (vec![Ge("abs(job_id)".into(), I64(42))], 0),
        (vec![Or(vec![ge(42), table.clone()])], 0),
        (vec![table.clone()], 0),
        (vec![Ge("job_id".into(), F64(42.5))], 0),
        (vec![Ge("job_id".into(), String("42".into()))], 0),
    ] {
        assert_eq!(ex.ExtractPredicates(&predicates), predicates);
        assert_eq!(ex.MinJobID, min);
        if min > 0 {
            assert_eq!(ex.ExplainInfo(), format!("min_job_id:{min}"));
        } else {
            assert!(!ex.ExplainInfo().contains("min_job_id"));
        }
        ex.ExtractPredicates(&[]);
        assert_eq!(ex.MinJobID, 0);
    }
    ex.ExtractPredicates(&[table, ge(42)]);
    assert_eq!(ex.ExplainInfo(), "table_name:[t], min_job_id:42");
}

#[test]
fn test_extract_commit_c4994b2() {
    use super::memtable_infoschema_extractor::*;
    use crate::{Predicate::*, PredicateValue::*};

    let id = Eq(TidbTableID.into(), I64(42));
    let name = Eq(TableName.into(), String("TABLES".into()));
    let schema = In(
        TableSchema.into(),
        vec![String("Db0".into()), String("Db1".into())],
    );
    let pattern = Like(TableName.into(), "TA%".into());
    let other = Gt("table_rows".into(), I64(3));
    let mut tables = InfoSchemaTablesExtractor::default();
    assert!(tables.ExtractPredicates(&[id.clone()]).is_empty());
    assert_eq!(
        tables.ExtractPredicates(&[
            name.clone(),
            id,
            pattern.clone(),
            schema.clone(),
            other.clone(),
            name.clone(),
        ]),
        [pattern, other.clone(), name.clone(), schema, name.clone()]
    );
    assert!(tables.HasTableName("tables"));
    assert!(tables.HasTableSchema("db0"));
    assert!(!tables.HasTableSchema("db2"));
    assert_eq!(
        tables.ExtractPredicates(&[
            name.clone(),
            other.clone(),
            Eq(TableName.into(), String("x".into()))
        ]),
        [other]
    );
    assert!(tables.Base.SkipRequest);
    assert_eq!(tables.ExtractPredicates(&[name.clone()]), [name]);
    assert!(!tables.Base.SkipRequest);

    let mut partitions = InfoSchemaPartitionsExtractor::default();
    let part = Eq(PartitionName.into(), String("P0".into()));
    assert_eq!(
        partitions.ExtractPredicates(&[
            In(TidbPartitionID.into(), vec![I64(11), I64(12)]),
            part.clone()
        ]),
        [part]
    );
    let log = Eq(MLogID.into(), I64(7));
    let view = Eq(MViewID.into(), I64(8));
    let base = Eq(BaseTableID.into(), I64(9));
    assert!(
        InfoSchemaTiDBMViewsExtractor::default()
            .ExtractPredicates(&[view.clone()])
            .is_empty()
    );
    assert_eq!(
        InfoSchemaTiDBMLogsExtractor::default().ExtractPredicates(&[log.clone(), base.clone()]),
        [base]
    );
    assert_eq!(
        InfoSchemaTiDBTableMViewDependenciesExtractor::default().ExtractPredicates(&[
            Eq(TableID.into(), I64(9)),
            log.clone(),
            view.clone(),
        ]),
        [log, view]
    );
}
