// Copyright 2026 AsterSQL.
// Copyright 2024 PingCAP, Inc.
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

// InfoSchema 无 testkit 依赖的单元测试（对应 `infoschema_nokit_test.go`）。
//
// 覆盖：schema 增删、脱敏策略（Masking Policy）惰性加载的重试/不重试语义、
// 从旧 InfoSchema 拷贝脱敏缓存时的 loaded 标志与通道继承规则、按名歧义解析、
// 以及表 ID 列表规范化。

// 对应 pkg/infoschema/infoschema_nokit_test.go。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::builder::apply_masking_copy;
use crate::error::ErrTableNotExists;
use crate::infoschema::{
    CiString, InfoSchema, InfoSchemaError, MaskingPolicyInfo, MaskingPolicyLoader, infoSchema,
    normalizeMaskingPolicyTableIDs,
};

/// 可统计调用次数的脱敏策略加载器桩，用于验证重试行为。
struct CountingLoader {
    calls: AtomicUsize,
    mode: LoaderMode,
}

/// 加载失败模式：通用错误可重试，表未就绪则标记已加载且不再重试。
#[derive(Clone, Copy)]
enum LoaderMode {
    GenericError,
    TableNotReady,
}

impl MaskingPolicyLoader for CountingLoader {
    fn load(
        &self,
        _table_ids: &[i64],
        _snapshot_ts: u64,
    ) -> Result<Vec<MaskingPolicyInfo>, InfoSchemaError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            LoaderMode::GenericError => Err(InfoSchemaError {
                code: "ErrTemporary",
                message: "temporary load failure".into(),
            }),
            LoaderMode::TableNotReady => Err(InfoSchemaError {
                code: ErrTableNotExists.mysql_name,
                message: "mysql.tidb_masking_policy".into(),
            }),
        }
    }
}

/// 验证 infoSchema 按名/按 ID 增删 schema。
#[test]
fn test_info_schema_add_del() {
    let mut is = infoSchema::new(0);
    is.add_schema(
        crate::infoschema::DBInfo {
            id: 1,
            name: CiString::new("test"),
            tables: Vec::new(),
            read_only: false,
            table_name_2_id: Default::default(),
        },
        Vec::new(),
    );
    assert!(is.SchemaExists(&CiString::new("test")));
    assert!(is.SchemaByID(1).is_some());
    assert!(is.del_schema(&CiString::new("test")));
    assert!(!is.SchemaExists(&CiString::new("test")));
    assert!(is.SchemaByID(1).is_none());
}

/// 通用加载错误时不应置 loaded，下次查询会再次调用 loader。
#[test]
fn test_load_masking_policies_retry_on_generic_error() {
    let loader = Arc::new(CountingLoader {
        calls: AtomicUsize::new(0),
        mode: LoaderMode::GenericError,
    });
    let is = infoSchema::new(0).with_masking_loader(loader.clone(), 0);

    // Trigger load via MaskingPolicyByName.
    assert_eq!(
        is.MaskingPolicyByName(&CiString::new("p"))
            .unwrap_err()
            .code,
        "ErrTemporary"
    );
    assert!(!is.masking_policies_loaded());
    assert_eq!(1, loader.calls.load(Ordering::SeqCst));

    assert_eq!(
        is.MaskingPolicyByName(&CiString::new("p"))
            .unwrap_err()
            .code,
        "ErrTemporary"
    );
    assert!(!is.masking_policies_loaded());
    assert_eq!(2, loader.calls.load(Ordering::SeqCst));
}

/// 表未就绪错误视为“已尝试加载”，置 loaded 且不再重试。
#[test]
fn test_load_masking_policies_no_retry_when_table_not_ready() {
    let loader = Arc::new(CountingLoader {
        calls: AtomicUsize::new(0),
        mode: LoaderMode::TableNotReady,
    });
    let is = infoSchema::new(0).with_masking_loader(loader.clone(), 0);

    assert!(
        is.MaskingPolicyByName(&CiString::new("p"))
            .unwrap()
            .is_none()
    );
    assert!(is.masking_policies_loaded());
    assert_eq!(1, loader.calls.load(Ordering::SeqCst));

    assert!(
        is.MaskingPolicyByName(&CiString::new("p"))
            .unwrap()
            .is_none()
    );
    assert_eq!(1, loader.calls.load(Ordering::SeqCst));
}

/// 从旧 InfoSchema 拷贝脱敏策略时，应继承 loaded=true 状态与策略内容。
#[test]
fn test_init_with_old_info_schema_copies_masking_loaded_state() {
    let old = infoSchema::new(0);
    old.set_masking_policies_loaded(true);
    old.put_masking_policy(MaskingPolicyInfo {
        id: 1,
        name: CiString::new("p"),
        table_id: 42,
        column_id: 7,
        ..Default::default()
    });

    let new_is = infoSchema::new(0);
    apply_masking_copy(&new_is, &old, false);

    assert!(new_is.masking_policies_loaded());
    let policy = new_is
        .MaskingPolicyByTableColumn(42, 7)
        .unwrap()
        .expect("policy should be copied");
    assert_eq!(1, policy.id);
}

/// 旧实例仍有加载通道时：策略仍拷贝，但强制 loaded=false（对应 Go 通道非空分支）。
#[test]
fn test_init_with_old_info_schema_does_not_inherit_masking_load_channel() {
    let old = infoSchema::new(0);
    old.set_masking_policies_loaded(false);
    old.put_masking_policy(MaskingPolicyInfo {
        id: 1,
        name: CiString::new("p"),
        table_id: 42,
        column_id: 7,
        ..Default::default()
    });

    let new_is = infoSchema::new(0);
    // Go: when old.maskingPoliciesLoadCh != nil, force loaded=false and clear channel.
    apply_masking_copy(&new_is, &old, true);

    assert!(!new_is.masking_policies_loaded());
    // Policies are still copied; loaded flag is forced false.
    let map = new_is.clone_masking_policies();
    assert_eq!(1, map.get(&42).unwrap().get(&7).unwrap().id);
}

/// 同名脱敏策略多于一条时按名查询返回 None（歧义）。
#[test]
fn test_masking_policy_by_name_ambiguous() {
    let is = infoSchema::new(0);
    is.set_masking_policies_loaded(true);
    is.put_masking_policy(MaskingPolicyInfo {
        id: 1,
        name: CiString::new("dup"),
        table_id: 101,
        column_id: 11,
        ..Default::default()
    });
    is.put_masking_policy(MaskingPolicyInfo {
        id: 2,
        name: CiString::new("dup"),
        table_id: 202,
        column_id: 22,
        ..Default::default()
    });

    assert!(
        is.MaskingPolicyByName(&CiString::new("dup"))
            .unwrap()
            .is_none()
    );
}

/// 规范化表 ID：过滤非正数、去重并排序；空输入表示无过滤条件。
#[test]
fn test_normalize_masking_policy_table_ids() {
    let (ids, has_filter) = normalizeMaskingPolicyTableIDs(&[]);
    assert!(!has_filter);
    assert!(ids.is_empty());

    let (ids, has_filter) = normalizeMaskingPolicyTableIDs(&[0, -1, 42, 42, 7]);
    assert!(has_filter);
    assert_eq!(vec![7, 42], ids);

    let (ids, has_filter) = normalizeMaskingPolicyTableIDs(&[0, -1]);
    assert!(has_filter);
    assert!(ids.is_empty());
}

#[test]
fn masking_snapshot_validity_and_monotonicity() {
    let cache = crate::NewCache(4);
    let first = Arc::new(infoSchema::new(1));
    cache.Insert(first.clone(), 10);
    assert!(!cache.GetBySnapshotTSWithValidity(20).1);
    cache.Insert(Arc::new(infoSchema::new(3)), 30);
    assert!(cache.GetBySnapshotTSWithValidity(20).0.is_none());
    cache.InsertEmptySchemaVersion(2);
    let (schema, bounded) = cache.GetBySnapshotTSWithValidity(20);
    assert!(bounded);
    let schema = schema.unwrap();
    schema.UpdateMaskingPolicySnapshotTS(20);
    schema.UpdateMaskingPolicySnapshotTS(15);
    assert_eq!(first.MaskingPolicySnapshotTS(), 20);
    assert!(!cache.GetBySnapshotTSWithValidity(30).1);
}

#[test]
fn masking_reload_replaces_old_entries_and_propagates_failure() {
    struct Empty;
    impl MaskingPolicyLoader for Empty {
        fn load(&self, ids: &[i64], ts: u64) -> Result<Vec<MaskingPolicyInfo>, InfoSchemaError> {
            assert!(ids.is_empty());
            assert_eq!(ts, 23);
            Ok(vec![])
        }
    }
    let schema = infoSchema::new(1).with_masking_loader(Arc::new(Empty), 12);
    schema.put_masking_policy(MaskingPolicyInfo::default());
    schema.UpdateMaskingPolicySnapshotTS(23);
    assert!(!schema.HasMaskingPolicies().unwrap());
    let schema = infoSchema::new(1).with_masking_loader(
        Arc::new(CountingLoader {
            calls: AtomicUsize::new(0),
            mode: LoaderMode::GenericError,
        }),
        1,
    );
    assert!(schema.AllMaskingPolicies().is_err());
    assert!(schema.MaskingPolicyByTableColumn(1, 2).is_err());
    assert!(schema.HasMaskingPolicies().is_err());
}

#[test]
fn masking_cancelled_initiator_releases_waiters_without_publishing_late_rows() {
    use std::sync::atomic::AtomicBool;
    use std::sync::Barrier;
    struct Gate(Barrier, AtomicUsize);
    impl MaskingPolicyLoader for Gate {
        fn load(&self, _: &[i64], _: u64) -> Result<Vec<MaskingPolicyInfo>, InfoSchemaError> {
            if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
                self.0.wait();
                self.0.wait();
                return Ok(vec![MaskingPolicyInfo {
                    table_id: 7,
                    column_id: 8,
                    ..Default::default()
                }]);
            }
            Ok(vec![])
        }
    }
    struct Cancel(AtomicBool);
    impl crate::RequestContext for Cancel {
        fn deadline(&self) -> Option<std::time::Instant> {
            None
        }
        fn is_done(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
        fn error(&self) -> Option<crate::ContextError> {
            self.0
                .load(Ordering::SeqCst)
                .then_some(crate::ContextError::Cancelled)
        }
        fn value(
            &self,
            _: &(dyn std::any::Any + Send + Sync),
        ) -> Option<&(dyn std::any::Any + Send + Sync)> {
            None
        }
    }
    let loader = Arc::new(Gate(Barrier::new(2), AtomicUsize::new(0)));
    let schema = Arc::new(infoSchema::new(2).with_masking_loader(loader.clone(), 10));
    let cancel = Arc::new(Cancel(AtomicBool::new(false)));
    let worker = {
        let schema = schema.clone();
        let cancel = cancel.clone();
        std::thread::spawn(move || schema.PreloadMaskingPolicies(cancel.as_ref()))
    };
    loader.0.wait();
    cancel.0.store(true, Ordering::SeqCst);
    assert_eq!(worker.join().unwrap().unwrap_err().code, "ErrContext");
    assert!(!schema.HasMaskingPolicies().unwrap());
    loader.0.wait();
    assert!(schema.MaskingPolicyByTableColumn(7, 8).unwrap().is_none());
    assert_eq!(loader.1.load(Ordering::SeqCst), 2);
}

#[test]
fn mdl_policy_source_replaces_both_ids_and_survives_detach() {
    let base = Arc::new(infoSchema::new(1));
    let latest = Arc::new(infoSchema::new(2));
    for schema in [&base, &latest] {
        schema.set_masking_policies_loaded(true);
    }
    for (schema, id, table, name) in [
        (&base, 1, 10, "old"),
        (&base, 2, 11, "stale"),
        (&base, 3, 20, "shared"),
        (&latest, 4, 11, "shared"),
        (&latest, 5, 30, "unrelated"),
    ] {
        schema.put_masking_policy(MaskingPolicyInfo {
            id,
            table_id: table,
            column_id: 7,
            name: CiString::new(name),
            ..Default::default()
        });
    }
    let mut extended = crate::infoschema::SessionExtendedInfoSchema::new(base);
    extended.SetMaskingPolicySchema(10, 11, latest);
    let detached = extended.DetachTemporaryTableInfoSchema();
    assert!(detached.HasMaskingPolicies().unwrap());
    assert_eq!(
        detached
            .MaskingPolicyByTableColumn(11, 7)
            .unwrap()
            .unwrap()
            .id,
        4
    );
    for name in ["old", "stale", "shared", "unrelated"] {
        assert!(
            detached
                .MaskingPolicyByName(&CiString::new(name))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        detached
            .AllMaskingPolicies()
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
}
