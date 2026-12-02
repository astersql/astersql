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

use crate::dumpservice_support_test::*;
use crate::{NewDumper, Storage, metadataFileName};

#[test]
fn TestKVMetadataSnapshotFailureAbortsExport() {
    let (service, requests) = service(metadata(&database(), &[table()]), None, Failure::Metadata);
    let (config, store) = config(&service.address);
    let mut dumper = NewDumper(config).unwrap();
    assert!(dumper.db.is_none());
    assert!(
        dumper
            .Dump()
            .unwrap_err()
            .msg
            .contains("metadata unavailable")
    );
    assert!(store.ReadFile(metadataFileName).is_err());
    assert!(store.files.lock().unwrap().is_empty());
    assert_eq!(
        requests.lock().unwrap().as_slice(),
        [
            ("/shards".into(), b"m".to_vec(), b"n".to_vec()),
            ("/data".into(), b"m".to_vec(), b"n".to_vec()),
        ]
    );
    dumper.Close().unwrap();
}
