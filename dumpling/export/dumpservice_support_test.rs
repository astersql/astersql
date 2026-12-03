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

use std::sync::{Arc, Mutex};
use std::time::Duration;

use astersql_kv::{IntHandle, Key};
use astersql_meta::transaction_meta_hash_key;
use astersql_meta_model::{
    ColumnInfo, DBInfo, EncodeDBInfo, EncodeTableInfo, SchemaState, TableInfo, ast::NewCIStr,
};
use astersql_tablecodec::{EncodeRow, EncodeRowKeyWithHandle, rowcodec::Encoder, types};
use bytes::Bytes;
use http::HeaderMap;
use schema_mysql::r#type as mysql;

use crate::dumpservice_client::tests::{TestService, response};
use crate::{Config, DefaultConfig, MemStorage};

pub(super) const TABLE_ID: i64 = 9;

pub(super) type Pairs = Vec<(Vec<u8>, Vec<u8>)>;
pub(super) type Requests = Arc<Mutex<Vec<(String, Vec<u8>, Vec<u8>)>>>;

pub(super) fn column(id: i64, name: &str, tp: u8) -> ColumnInfo {
    let mut column = ColumnInfo {
        ID: id,
        Name: NewCIStr(name),
        Offset: id as isize - 1,
        State: SchemaState::Public,
        ..ColumnInfo::default()
    };
    column.SetType(tp);
    column
}

pub(super) fn table() -> TableInfo {
    let mut id = column(1, "id", mysql::TypeLonglong);
    id.FieldType.AddFlag(mysql::PriKeyFlag | mysql::NotNullFlag);
    let mut value = column(2, "val", mysql::TypeVarchar);
    value.FieldType.SetFlen(20);
    value.FieldType.SetCharset("utf8mb4".into());
    value.FieldType.SetCollate("utf8mb4_bin".into());
    TableInfo {
        ID: TABLE_ID,
        Name: NewCIStr("t"),
        State: SchemaState::Public,
        Charset: "utf8mb4".into(),
        Collate: "utf8mb4_bin".into(),
        PKIsHandle: true,
        Columns: vec![id, value],
        ..TableInfo::default()
    }
}

pub(super) fn database() -> DBInfo {
    DBInfo {
        ID: 5,
        Name: NewCIStr("app"),
        Charset: "utf8mb4".into(),
        Collate: "utf8mb4_bin".into(),
        State: SchemaState::Public,
        ..DBInfo::default()
    }
}

pub(super) fn metadata(db: &DBInfo, tables: &[TableInfo]) -> Pairs {
    let mut pairs = vec![(
        transaction_meta_hash_key(b"DBs", format!("DB:{}", db.ID).as_bytes()).0,
        EncodeDBInfo(db).unwrap(),
    )];
    pairs.extend(tables.iter().map(|table| {
        (
            transaction_meta_hash_key(
                format!("DB:{}", db.ID).as_bytes(),
                format!("Table:{}", table.ID).as_bytes(),
            )
            .0,
            EncodeTableInfo(table).unwrap(),
        )
    }));
    pairs
}

pub(super) fn row_key(id: i64) -> Key {
    EncodeRowKeyWithHandle(TABLE_ID, Box::new(IntHandle(id)))
}

pub(super) fn row(id: i64, value: types::Datum, new_format: bool) -> (Vec<u8>, Vec<u8>) {
    (
        row_key(id).0,
        EncodeRow(
            None,
            vec![value],
            vec![2],
            Vec::new(),
            None,
            None,
            Encoder::new(new_format),
        )
        .unwrap(),
    )
}

pub(super) fn records() -> Pairs {
    vec![
        row(1, types::NewBytesDatum(b"hello".to_vec()), true),
        row(2, types::Datum::default(), false),
    ]
}

pub(super) fn encode_pairs<'a>(pairs: impl Iterator<Item = &'a (Vec<u8>, Vec<u8>)>) -> Bytes {
    let mut data = Vec::new();
    for (key, value) in pairs {
        data.extend_from_slice(&(key.len() as u32).to_le_bytes());
        data.extend_from_slice(&(value.len() as u32).to_le_bytes());
        data.extend_from_slice(key);
        data.extend_from_slice(value);
    }
    data.into()
}

pub(super) fn scan_trailers(status: &'static str, error: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-dumper-scan-status", status.parse().unwrap());
    if !error.is_empty() {
        headers.insert("x-dumper-scan-error", error.parse().unwrap());
    }
    headers
}

pub(super) fn request_range(request: &http::Request<h2::RecvStream>) -> (Vec<u8>, Vec<u8>) {
    let mut values = request.uri().query().unwrap().split('&');
    let end = hex::decode(values.next().unwrap().strip_prefix("end_key_hex=").unwrap()).unwrap();
    let start = hex::decode(
        values
            .next()
            .unwrap()
            .strip_prefix("start_key_hex=")
            .unwrap(),
    )
    .unwrap();
    assert!(values.next().is_none());
    (start, end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    None,
    Metadata,
    Shards,
    Data,
}

pub(super) fn service(
    pairs: Pairs,
    split: Option<Key>,
    failure: Failure,
) -> (TestService, Requests) {
    let requests = Requests::default();
    let recorded = requests.clone();
    let service = TestService::new(move |request, respond| {
        let (start, end) = request_range(&request);
        let path = request.uri().path();
        recorded
            .lock()
            .unwrap()
            .push((path.into(), start.clone(), end.clone()));
        let metadata = start.first() == Some(&b'm');
        if path == "/shards" {
            if !metadata && failure == Failure::Shards {
                return response(respond, 503, "shard discovery failed", None);
            }
            let mut boundaries = vec![start.clone()];
            if let Some(split) = &split
                && start < split.0
                && split.0 < end
            {
                boundaries.push(split.0.clone());
            }
            boundaries.push(end);
            let ranges: Vec<_> = boundaries
                .windows(2)
                .map(|window| {
                    serde_json::json!({
                        "start_key_hex": hex::encode(&window[0]),
                        "end_key_hex": hex::encode(&window[1]),
                    })
                })
                .collect();
            response(
                respond,
                200,
                serde_json::json!({"ranges": ranges}).to_string(),
                None,
            );
        } else {
            assert_eq!(path, "/data");
            let trailers = match (metadata, failure) {
                (true, Failure::Metadata) => scan_trailers("failed", "metadata+unavailable"),
                (false, Failure::Data) => scan_trailers("failed", "records+unavailable"),
                _ => scan_trailers("complete", ""),
            };
            let data = encode_pairs(pairs.iter().filter(|(key, _)| *key >= start && *key < end));
            response(respond, 200, data, Some(trailers));
        }
    });
    (service, requests)
}

pub(super) fn config(address: &str) -> (Config, Arc<MemStorage>) {
    let mut config = DefaultConfig();
    config.StatusAddr.clear();
    config.DumpService = address.into();
    let store = Arc::new(MemStorage::new("memory"));
    config.ExtStorage = Some(store.clone());
    (config, store)
}

#[test]
fn test_start_commit_41efd86_without_client() {
    let (service, _) = service(Vec::new(), None, Failure::None);
    let socket = crate::dumpservice_client::parse_socket_url(&service.address).unwrap();
    assert!(socket.exists());

    drop(service);

    assert!(!socket.exists());
}

#[tokio::test]
async fn test_start_commit_41efd86_closes_active_connection() {
    let (service, requests) = service(Vec::new(), None, Failure::None);
    let socket = crate::dumpservice_client::parse_socket_url(&service.address).unwrap();
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (client, connection) = h2::client::handshake(stream).await.unwrap();
    let connection = tokio::spawn(connection);
    let mut client = client.ready().await.unwrap();
    let request = http::Request::get("http://dump-service/shards?end_key_hex=7a&start_key_hex=61")
        .body(())
        .unwrap();
    let (response, _) = client.send_request(request, true).unwrap();
    assert_eq!(response.await.unwrap().status(), http::StatusCode::OK);
    assert_eq!(
        *requests.lock().unwrap(),
        [(String::from("/shards"), b"a".to_vec(), b"z".to_vec())]
    );
    assert!(!connection.is_finished());

    drop(service);

    assert!(!socket.exists());
    let _ = tokio::time::timeout(Duration::from_secs(1), connection)
        .await
        .expect("client still connected after test service cleanup")
        .expect("HTTP/2 client task panicked");
    assert!(client.ready().await.is_err());
}
