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

use std::sync::mpsc;
use std::time::Duration;

use crate::dumpservice_client::tests::{TestService, response};
use crate::dumpservice_support_test::*;
use crate::*;

#[test]
fn TestDumpServiceFromTiDBStorage() {
    let mut pairs = metadata(&database(), &[table()]);
    pairs.extend(records());
    let (service, requests) = service(pairs, Some(row_key(2)), Failure::None);
    let (mut config, store) = config(&service.address);
    config.FileType = "csv".into();
    config.FileSize = 1024;
    let mut dumper = NewDumper(config).unwrap();
    assert!(dumper.db.is_none());
    assert!(dumper.pd_client.is_none());
    dumper.Dump().unwrap();
    assert_eq!(dumper.totalTables.load(Ordering::SeqCst), 1);
    assert_eq!(dumper.metrics.completedChunks.load(Ordering::SeqCst), 2);
    assert_eq!(
        store.ReadFile("app.t.0000000000000.csv").unwrap(),
        b"\"id\",\"val\"\r\n1,\"hello\"\r\n"
    );
    assert_eq!(
        store.ReadFile("app.t.0000000010000.csv").unwrap(),
        b"\"id\",\"val\"\r\n2,\\N\r\n"
    );
    let metadata = String::from_utf8(store.ReadFile(metadataFileName).unwrap()).unwrap();
    assert!(metadata.contains("Finished dump at:"));
    assert!(store.ReadFile("app-schema-create.sql").is_ok());
    assert!(store.ReadFile("app.t-schema.sql").is_ok());
    let calls = requests.lock().unwrap();
    let prefix = astersql_tablecodec::GenTableRecordPrefix(TABLE_ID);
    let end = prefix.PrefixNext();
    assert!(calls.contains(&("/shards".into(), prefix.0, end.0)));
    assert_eq!(
        calls
            .iter()
            .filter(|(path, key, _)| path == "/data" && key.starts_with(b"t"))
            .count(),
        2
    );
    dumper.Close().unwrap();
    dumper.Close().unwrap();
}

#[test]
fn TestDumpServiceLifecycle() {
    for (failure, expected) in [
        (Failure::None, None),
        (Failure::Data, Some("records unavailable")),
        (Failure::Shards, Some("shard discovery failed")),
    ] {
        let mut pairs = metadata(&database(), &[table()]);
        pairs.extend(records());
        let (service, _) = service(pairs, None, failure);
        let (config, store) = config(&service.address);
        let mut dumper = NewDumper(config).unwrap();
        let result = dumper.Dump();
        if let Some(expected) = expected {
            assert!(result.unwrap_err().msg.contains(expected));
            assert!(store.ReadFile(metadataFileName).is_err());
        } else {
            result.unwrap();
            assert!(store.ReadFile(metadataFileName).is_ok());
        }
        dumper.Close().unwrap();
        assert!(std::path::Path::new(service.address.strip_prefix("unix://").unwrap()).exists());
    }

    let (started, reading) = mpsc::sync_channel(1);
    let (finished, closed) = mpsc::sync_channel(1);
    let pairs = metadata(&database(), &[table()]);
    let service = TestService::new(move |request, mut respond| {
        let (start, end) = request_range(&request);
        if request.uri().path() == "/shards" {
            response(respond, 200, serde_json::json!({
                "ranges": [{"start_key_hex": hex::encode(&start), "end_key_hex": hex::encode(&end)}],
            }).to_string(), None);
        } else if start == b"m" {
            response(
                respond,
                200,
                encode_pairs(pairs.iter()),
                Some(scan_trailers("complete", "")),
            );
        } else {
            let mut stream = respond
                .send_response(http::Response::new(()), false)
                .unwrap();
            started.send(()).unwrap();
            let finished = finished.clone();
            tokio::spawn(async move {
                let _ = std::future::poll_fn(|cx| stream.poll_reset(cx)).await;
                let _ = finished.send(());
            });
        }
    });
    let (config, store) = config(&service.address);
    let mut dumper = NewDumper(config).unwrap();
    let cancel = dumper.cancel.as_ref().unwrap().clone();
    let worker = std::thread::spawn(move || {
        let result = dumper.Dump();
        dumper.Close().unwrap();
        result
    });
    let ready = reading.recv_timeout(Duration::from_secs(3));
    cancel.call();
    ready.unwrap();
    assert!(
        worker
            .join()
            .unwrap()
            .unwrap_err()
            .msg
            .contains("context canceled")
    );
    closed.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(store.ReadFile(metadataFileName).is_err());
}

#[test]
fn TestDumpServiceColumnFilterValidation() {
    for (columns, no_schemas, no_data, expected) in [
        ("missing", false, false, Some("no writable columns")),
        ("missing", true, false, Some("no writable columns")),
        ("val", true, false, None),
        ("val", false, true, None),
    ] {
        let mut pairs = metadata(&database(), &[table()]);
        pairs.extend(records());
        let (service, calls) = service(pairs, None, Failure::None);
        let (mut config, store) = config(&service.address);
        config.NoSchemas = no_schemas;
        config.NoData = no_data;
        config
            .parseColumnFilterOptions(
                &[format!(
                    r#"{{ matcher = ["app.t"], columns = ["{columns}"] }}"#
                )],
                "",
                false,
            )
            .unwrap();
        let mut dumper = NewDumper(config).unwrap();
        let result = dumper.Dump();
        if let Some(expected) = expected {
            assert!(result.unwrap_err().msg.contains(expected));
            assert!(store.files.lock().unwrap().is_empty());
        } else {
            result.unwrap();
            assert_eq!(store.ReadFile("app.t-schema.sql").is_ok(), !no_schemas);
            assert_eq!(store.ReadFile("app.t.000000000.sql").is_ok(), !no_data);
            assert_eq!(
                calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, key, _)| key.starts_with(b"t")),
                !no_data
            );
        }
        dumper.Close().unwrap();
    }
}

#[test]
fn test_dump_service_projection_rejects_partition_and_foreign_key_dependencies() {
    use astersql_meta_model::{
        FKInfo, FKVersion1, PartitionDefinition, PartitionInfo, ast::NewCIStr,
    };

    let db = database();
    let mut partitioned = table();
    partitioned.Partition = Some(PartitionInfo {
        Enable: true,
        Type: astersql_meta_model::ast::PartitionTypeRange,
        Expr: "`id`".into(),
        Definitions: vec![PartitionDefinition {
            ID: 10,
            Name: NewCIStr("p0"),
            LessThan: vec!["MAXVALUE".into()],
            ..Default::default()
        }],
        ..Default::default()
    });
    let (instance, _) = service(metadata(&db, &[partitioned]), None, Failure::None);
    let (mut conf, store) = config(&instance.address);
    conf.parseColumnFilterOptions(
        &[r#"{ matcher = ["app.t"], columns = ["val"] }"#.into()],
        "",
        false,
    )
    .unwrap();
    let mut dumper = NewDumper(conf).unwrap();
    assert!(dumper.Dump().unwrap_err().msg.contains("partition"));
    assert!(store.files.lock().unwrap().is_empty());
    dumper.Close().unwrap();

    let mut child = table();
    child.ID += 1;
    child.Name = NewCIStr("child");
    child.ForeignKeys.push(FKInfo {
        Name: NewCIStr("parent_fk"),
        RefSchema: db.Name.clone(),
        RefTable: NewCIStr("t"),
        Cols: vec![NewCIStr("id")],
        RefCols: vec![NewCIStr("id")],
        Version: FKVersion1,
        ..Default::default()
    });
    let (instance, _) = service(metadata(&db, &[table(), child]), None, Failure::None);
    let (mut conf, store) = config(&instance.address);
    conf.parseColumnFilterOptions(
        &[r#"{ matcher = ["app.t"], columns = ["val"] }"#.into()],
        "",
        false,
    )
    .unwrap();
    let mut dumper = NewDumper(conf).unwrap();
    let error = dumper.Dump().unwrap_err().msg;
    assert!(
        error.contains("foreign key") && error.contains("id"),
        "{error}"
    );
    assert!(store.files.lock().unwrap().is_empty());
    dumper.Close().unwrap();
}

#[test]
fn test_dump_service_creates_files_in_the_configured_local_directory() {
    let mut pairs = metadata(&database(), &[table()]);
    pairs.extend(records());
    let (service, _) = service(pairs, None, Failure::None);
    let output = std::env::temp_dir().join(format!(
        "dumpling-output-{}",
        std::path::Path::new(service.address.strip_prefix("unix://").unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy(),
    ));
    let (mut config, _) = config(&service.address);
    config.ExtStorage = None;
    config.OutputDirPath = output.to_str().unwrap().into();
    let mut dumper = NewDumper(config).unwrap();
    dumper.Dump().unwrap();
    dumper.Close().unwrap();
    assert!(
        std::fs::read_to_string(output.join("metadata"))
            .unwrap()
            .contains("Finished dump at:")
    );
    assert!(
        std::fs::read_to_string(output.join("app.t.000000000.sql"))
            .unwrap()
            .contains("hello")
    );
    for file in std::fs::read_dir(&output).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    std::fs::remove_dir(output).unwrap();
}

#[test]
fn test_dump_service_discovers_each_physical_partition() {
    use astersql_meta_model::{PartitionDefinition, PartitionInfo, ast::NewCIStr};
    use astersql_tablecodec::{EncodeRowKeyWithHandle, GenTableRecordPrefix};

    let mut partitioned = table();
    partitioned.Partition = Some(PartitionInfo {
        Enable: true,
        Type: astersql_meta_model::ast::PartitionTypeRange,
        Expr: "`id`".into(),
        Definitions: [(10, "p0", "2"), (11, "p1", "MAXVALUE")]
            .into_iter()
            .map(|(id, name, upper)| PartitionDefinition {
                ID: id,
                Name: NewCIStr(name),
                LessThan: vec![upper.into()],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    let mut pairs = metadata(&database(), &[partitioned]);
    for ((_, value), (handle, physical)) in records().into_iter().zip([(1, 10), (2, 11)]) {
        pairs.push((
            EncodeRowKeyWithHandle(physical, Box::new(astersql_kv::IntHandle(handle))).0,
            value,
        ));
    }
    let (service, requests) = service(pairs, None, Failure::None);
    let (mut conf, store) = config(&service.address);
    conf.NoSchemas = true;
    conf.FileType = FileFormatCSVString.into();
    let mut dumper = NewDumper(conf).unwrap();
    dumper.Dump().unwrap();
    let ranges: Vec<_> = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|item| item.0 == "/shards")
        .map(|item| (item.1.clone(), item.2.clone()))
        .collect();
    let mut expected = vec![(b"m".to_vec(), b"n".to_vec())];
    for id in [10, 11] {
        let prefix = GenTableRecordPrefix(id);
        let next = prefix.PrefixNext();
        expected.push((prefix.0, next.0));
    }
    assert_eq!(ranges, expected);
    assert!(store.ReadFile("app.t.000000000.csv").is_ok());
    assert!(store.ReadFile("app.t.000000001.csv").is_ok());
    dumper.Close().unwrap();
}

#[test]
fn test_dump_service_restores_common_handle_and_original_default() {
    use astersql_meta_model::{DefaultValue, IndexColumn, IndexInfo, ast::NewCIStr};
    use astersql_tablecodec::{
        EncodeRow, EncodeRowKeyWithHandle, codec, rowcodec::Encoder, time, types,
    };
    use schema_mysql::r#type as mysql;

    let mut model = table();
    model.PKIsHandle = false;
    model.IsCommonHandle = true;
    model.Indices.push(IndexInfo {
        Primary: true,
        Unique: true,
        Name: NewCIStr("PRIMARY"),
        Columns: vec![IndexColumn {
            Name: NewCIStr("id"),
            Offset: 0,
            Length: -1,
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut added = column(3, "added", mysql::TypeLong);
    added.FieldType.AddFlag(mysql::NotNullFlag);
    added.SetDefaultValue(Some(DefaultValue::Int(8))).unwrap();
    added
        .SetOriginDefaultValue(Some(DefaultValue::Int(7)))
        .unwrap();
    model.Columns.push(added);
    let mut pairs = metadata(&database(), &[model]);
    let bytes = codec::EncodeKey(time::UTC, Vec::new(), vec![types::NewIntDatum(42)]).unwrap();
    let handle = astersql_kv::NewCommonHandle(bytes).unwrap();
    let key = EncodeRowKeyWithHandle(TABLE_ID, Box::new(handle));
    let raw = EncodeRow(
        None,
        vec![types::NewBytesDatum(b"common".to_vec())],
        vec![2],
        Vec::new(),
        None,
        None,
        Encoder::new(true),
    )
    .unwrap();
    pairs.push((key.0, raw));
    let (service, _) = service(pairs, None, Failure::None);
    let (mut conf, store) = config(&service.address);
    conf.NoSchemas = true;
    conf.NoHeader = true;
    conf.FileType = FileFormatCSVString.into();
    let mut dumper = NewDumper(conf).unwrap();
    dumper.Dump().unwrap();
    assert_eq!(
        store.ReadFile("app.t.000000000.csv").unwrap(),
        b"42,\"common\",7\r\n"
    );
    dumper.Close().unwrap();
}
