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

use crate::dumpservice_support_test::*;
use crate::*;

#[test]
fn TestDumpServiceMatchesSQLDump() {
    let cases = [
        ("sql", CSVDialect::CSVDialectDefault),
        ("csv", CSVDialect::CSVDialectDefault),
        ("csv", CSVDialect::CSVDialectSnowflake),
        ("parquet", CSVDialect::CSVDialectDefault),
    ];
    for (format, dialect) in cases {
        let mut pairs = metadata(&database(), &[table()]);
        pairs.extend(records());
        pairs.push(row(
            3,
            astersql_tablecodec::types::NewBytesDatum(vec![]),
            true,
        ));
        let (service, _) = service(pairs, None, Failure::None);
        let (mut conf, store) = config(&service.address);
        conf.FileType = format.into();
        conf.CsvOutputDialect = dialect;
        let mut dumper = NewDumper(conf).unwrap();
        dumper.Dump().unwrap();
        let filename = format!("app.t.000000000.{format}");
        let kv = store.ReadFile(&filename).unwrap();

        let mut baseline = dumper.conf.clone_for_mutate();
        baseline.DumpService.clear();
        baseline.ServerInfo.ServerType = ServerType::ServerTypeTiDB;
        let base_store = Arc::new(MemStorage::new("sql"));
        let conn = Conn::new();
        conn.seed_query(
            "SELECT `id`,`val` FROM `app`.`t`",
            vec!["id".into(), "val".into()],
            vec![
                vec![Some(b"1".to_vec()), Some(b"hello".to_vec())],
                vec![Some(b"2".to_vec()), None],
                vec![Some(b"3".to_vec()), Some(vec![])],
            ],
        );
        let meta = tableMeta {
            database: "app".into(),
            table: "t".into(),
            col_types: vec![
                ColumnType {
                    name: "id".into(),
                    database_type_name: "BIGINT".into(),
                    nullable: false,
                    precision: 0,
                    scale: 0,
                },
                ColumnType {
                    name: "val".into(),
                    database_type_name: "VARCHAR".into(),
                    nullable: true,
                    precision: 0,
                    scale: 0,
                },
            ],
            source_col_types: vec![],
            selected_field: "`id`,`val`".into(),
            spec_cmts: getSpecialComments(ServerType::ServerTypeTiDB),
            show_create_table: String::new(),
            show_create_view: String::new(),
            avg_row_length: 0,
            has_implicit_row_id: false,
        };
        NewWriter(
            tcontext::Background(),
            0,
            Arc::new(baseline),
            conn,
            base_store.clone(),
            None,
        )
        .WriteTableData(
            &meta,
            &mut newTableData("SELECT `id`,`val` FROM `app`.`t`", 2, false),
            0,
        )
        .unwrap();
        let sql = base_store.ReadFile(&filename).unwrap();
        if format == "parquet" {
            use parquet::file::reader::{FileReader, SerializedFileReader};
            let decode = |data| {
                SerializedFileReader::new(bytes::Bytes::from(data))
                    .unwrap()
                    .get_row_iter(None)
                    .unwrap()
                    .map(|row| row.unwrap().to_string())
                    .collect::<Vec<_>>()
            };
            assert_eq!(decode(kv), decode(sql));
        } else {
            assert_eq!(kv, sql, "{format:?} {dialect:?}");
            if format == "sql" {
                assert!(kv.starts_with(
                    b"/*!40014 SET FOREIGN_KEY_CHECKS=0*/;\n/*!40101 SET NAMES binary*/;\n"
                ));
            }
        }
        dumper.Close().unwrap();
    }
}

#[test]
fn test_dump_service_generated_columns_and_binary_csv() {
    use astersql_tablecodec::{EncodeRow, rowcodec::Encoder, types};
    use schema_mysql::r#type as mysql;
    let mut table = table();
    let mut stored = column(3, "stored", mysql::TypeLonglong);
    stored.GeneratedExprString = "`id` + 1".into();
    stored.GeneratedStored = true;
    let mut virtual_column = column(4, "virtual_col", mysql::TypeLonglong);
    virtual_column.GeneratedExprString = "`id` + 2".into();
    let mut binary = column(5, "bytes", mysql::TypeBlob);
    binary.FieldType.SetCharset("binary".into());
    binary.FieldType.SetCollate("binary".into());
    table.Columns.extend([stored, virtual_column, binary]);
    let pairs = {
        let mut pairs = metadata(&database(), &[table]);
        pairs.push((
            row_key(1).0,
            EncodeRow(
                None,
                vec![
                    types::NewBytesDatum(b"same".to_vec()),
                    types::NewIntDatum(2),
                    types::NewBytesDatum(vec![0, 0xff]),
                ],
                vec![2, 3, 5],
                Vec::new(),
                None,
                None,
                Encoder::new(true),
            )
            .unwrap(),
        ));
        pairs
    };
    for (mode, stores_generated) in [
        (GeneratedColumnsNone, false),
        (GeneratedColumnsStored, true),
    ] {
        let (service, _) = service(pairs.clone(), None, Failure::None);
        let (mut conf, store) = config(&service.address);
        conf.FileType = FileFormatCSVString.into();
        conf.IncludeGeneratedColumns = mode.into();
        conf.CsvOutputDialect = CSVDialect::CSVDialectSnowflake;
        let mut dumper = NewDumper(conf).unwrap();
        dumper.Dump().unwrap();
        let schema = String::from_utf8(store.ReadFile("app.t-schema.sql").unwrap()).unwrap();
        assert!(
            schema.contains("GENERATED ALWAYS AS (`id` + 1) STORED"),
            "{schema}"
        );
        assert!(
            schema.contains("GENERATED ALWAYS AS (`id` + 2) VIRTUAL"),
            "{schema}"
        );
        let data = String::from_utf8(store.ReadFile("app.t.000000000.csv").unwrap()).unwrap();
        let header = data.lines().next().unwrap();
        assert_eq!(header.contains("stored"), stores_generated, "{data}");
        assert!(!header.contains("virtual_col"), "{data}");
        assert!(data.to_ascii_lowercase().contains("00ff"), "{data}");
        dumper.Close().unwrap();
    }
}
