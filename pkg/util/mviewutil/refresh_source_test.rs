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

use super::refresh_source::*;
use astersql_meta_model::{MaterializedViewInfo, TableInfo};
use std::sync::Arc;

#[test]
fn resolve_refresh_sources() {
    let mut mv = TableInfo::default();
    assert!(resolve(100, |_| Ok(None)).is_err());
    assert!(resolve(100, |_| Ok(Some(Arc::new(mv.clone())))).is_err());
    mv.MaterializedView = Some(MaterializedViewInfo::default());
    for (ids, logs) in [
        (vec![], vec![]),
        (vec![2, 1], vec![10, 20]),
        (vec![3, 2, 1], vec![0, 10]),
        (vec![4], vec![]),
    ] {
        mv.MaterializedView.as_mut().unwrap().BaseTableIDs = ids.clone();
        let result = resolve(100, |id| {
            if id == 100 {
                return Ok(Some(Arc::new(mv.clone())));
            }
            if id == 4 {
                return Ok(None);
            }
            let mut t = TableInfo::default();
            t.ID = id;
            if id == 1 || ids.len() == 2 {
                t.MaterializedViewBase
                    .get_or_insert_with(Default::default)
                    .MLogID = id * 10;
            }
            Ok(Some(Arc::new(t)))
        });
        if logs.is_empty() {
            assert!(result.is_err());
            continue;
        }
        let sources = result.unwrap();
        assert_eq!(log_ids(&sources), logs);
        assert_eq!(sources[0].TableID, 1);
        assert_eq!(sources[1].TableID, 2);
    }
}

#[test]
fn output_mlog_refresh_advisory_lock_name() {
    assert_eq!(
        crate::refresh_advisory_lock_name(12, 345),
        "mv_refresh_12_345"
    );
}

#[test]
fn test_purge_advisory_lock_name_commit_36b2c7f() {
    assert_eq!(crate::purge_advisory_lock_name(123), "mlog_purge_123");
}
