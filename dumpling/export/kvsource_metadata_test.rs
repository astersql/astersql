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

use astersql_kv::{Context, Getter, Key, Retriever, Snapshot};

use crate::dumpservice_client::Client;
use crate::dumpservice_support_test::*;
use crate::kvsource_metadata::{Metadata, MetadataSnapshot};
use crate::tcontext;

#[test]
fn TestMetadataSnapshotMatchesSQLMetadata() {
    let db = database();
    let mut table = table();
    table.Columns[0]
        .FieldType
        .AddFlag(schema_mysql::r#type::AutoIncrementFlag);
    let mut pairs = metadata(&db, std::slice::from_ref(&table));
    let auto_id_key = astersql_meta::transaction_meta_hash_key(
        format!("DB:{}", db.ID).as_bytes(),
        &astersql_meta::auto_table_id_key(table.ID),
    );
    pairs.push((auto_id_key.0, b"41".to_vec()));
    pairs.reverse();
    let mut ordered = pairs.clone();
    ordered.sort();
    let split = Key(ordered[1].0.clone());
    let (service, requests) = service(pairs, Some(split), Failure::None);
    let context = tcontext::Background();
    let client = Client::new(&service.address).unwrap();
    let snapshot = MetadataSnapshot::new(&context, client.clone()).unwrap();
    let key = Key(ordered[0].0.clone());
    assert_eq!(
        snapshot
            .Get(&Context::default(), key.clone(), &[])
            .unwrap()
            .Value,
        ordered[0].1
    );
    let batch = snapshot
        .BatchGet(&Context::default(), &[key, Key(b"missing".to_vec())], &[])
        .unwrap();
    assert_eq!(batch.len(), 1);
    let mut forward = snapshot.Iter(Key::default(), None).unwrap();
    for (key, value) in &ordered {
        assert!(forward.Valid());
        assert_eq!((&forward.Key().0, &forward.Value()), (key, value));
        forward.Next().unwrap();
    }
    assert!(!forward.Valid());
    let mut reverse = snapshot.IterReverse(None, None).unwrap();
    for (key, _) in ordered.iter().rev() {
        assert_eq!(&reverse.Key().0, key);
        reverse.Next().unwrap();
    }
    assert!(!reverse.Valid());
    assert_eq!(
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|item| item.0 == "/data")
            .count(),
        2
    );
    let metadata = Metadata::new(snapshot);
    let dbs = metadata.databases().unwrap();
    assert_eq!(dbs.len(), 1);
    assert_eq!(
        (&dbs[0].Name, dbs[0].ID, &dbs[0].Charset),
        (&db.Name, db.ID, &db.Charset)
    );
    let tables = metadata.tables(&db).unwrap();
    assert_eq!(
        metadata.auto_id(db.ID, &tables[0]).unwrap(),
        (Some(42), None)
    );
    assert!(
        crate::kvsource_schema::create_table(&metadata, &db, &tables[0])
            .unwrap()
            .contains("AUTO_INCREMENT=42")
    );
    assert_eq!(tables.len(), 1);
    assert_eq!(
        (&tables[0].Name, tables[0].ID, tables[0].PKIsHandle),
        (&table.Name, table.ID, true)
    );
    assert_eq!(
        tables[0]
            .Columns
            .iter()
            .map(|c| c.Name.O.as_str())
            .collect::<Vec<_>>(),
        ["id", "val"]
    );
}

#[test]
fn test_dump_service_metadata_rejects_duplicate_and_out_of_range_keys() {
    use crate::dumpservice_client::tests::{TestService, response};
    for (pairs, message) in [
        (
            vec![(b"m1".to_vec(), vec![1]), (b"m1".to_vec(), vec![2])],
            "duplicate metadata key",
        ),
        (vec![(b"n1".to_vec(), vec![1])], "outside shard"),
    ] {
        let service = TestService::new(move |request, respond| {
            if request.uri().path() == "/shards" {
                response(
                    respond,
                    200,
                    r#"{"ranges":[{"start_key_hex":"6d","end_key_hex":"6e"}]}"#,
                    None,
                );
            } else {
                response(
                    respond,
                    200,
                    encode_pairs(pairs.iter()),
                    Some(scan_trailers("complete", "")),
                );
            }
        });
        let context = tcontext::Background();
        let client = Client::new(&service.address).unwrap();
        let snapshot = MetadataSnapshot::new(&context, client).unwrap();
        for _ in 0..2 {
            let error = snapshot.Iter(Key::default(), None).err().unwrap();
            assert!(error.to_string().contains(message), "{error}");
        }
    }
}
