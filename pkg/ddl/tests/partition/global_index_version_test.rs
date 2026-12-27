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

// 全局索引（Global Index）版本与能力开关相关单元测试。
//
// 全局索引跨分区表所有物理分区维护一份唯一/二级索引，区别于每个分区各自一份的本地索引。
// `GlobalIndexVersion`（Legacy / V1 / V2）标记元数据格式代际；
// `Get/SetGlobalIndexV1Supported` 控制集群是否接受 V1 能力边界。

use astersql_ddl::index::{global_index_handle_equal, set_global_index_version};
use astersql_kv::{self as kv, Handle, IntHandle, NewPartitionHandle};
use astersql_meta_model::{
    BackfillStateReadyToMerge, ColumnInfo, GetGlobalIndexV1Supported, GlobalIndexVersionLegacy,
    GlobalIndexVersionV1, GlobalIndexVersionV2, IndexColumn, IndexInfo, SchemaState,
    SetGlobalIndexV1Supported, TableInfo,
};
use astersql_parser_ast::NewCIStr;
use astersql_parser_mysql::r#type::{NotNullFlag, PreventNullInsertFlag};
use astersql_testkit::TestKit;
use astersql_testkit::mockstore::CreateAnalyzeStatsStore;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static GLOBAL_INDEX_SUPPORT_LOCK: Mutex<()> = Mutex::new(());

struct GlobalIndexSupportGuard(bool);

impl Drop for GlobalIndexSupportGuard {
    fn drop(&mut self) {
        SetGlobalIndexV1Supported(self.0);
    }
}

fn column(name: &str, not_null: bool) -> ColumnInfo {
    let mut column = ColumnInfo {
        Name: NewCIStr(name),
        ..Default::default()
    };
    if not_null {
        column.SetFlag(NotNullFlag);
    }
    column
}

fn index(global: bool, unique: bool, column_name: &str) -> IndexInfo {
    IndexInfo {
        Global: global,
        Unique: unique,
        Columns: vec![IndexColumn {
            Name: NewCIStr(column_name),
            Offset: 0,
            Length: -1,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// 验证 V1 能力开关可读写，且三个版本常量边界值稳定（0/1/2）。
#[test]
fn global_index_capability_switch_preserves_all_version_boundaries() {
    let _lock = GLOBAL_INDEX_SUPPORT_LOCK.lock().unwrap();
    // 先保存原值，测完再还原，避免污染其它测试。
    let original = GetGlobalIndexV1Supported();
    SetGlobalIndexV1Supported(false);
    assert!(!GetGlobalIndexV1Supported());
    SetGlobalIndexV1Supported(true);
    assert!(GetGlobalIndexV1Supported());
    SetGlobalIndexV1Supported(original);

    assert_eq!(GlobalIndexVersionLegacy, 0);
    assert_eq!(GlobalIndexVersionV1, 1);
    assert_eq!(GlobalIndexVersionV2, 2);
}

/// Go `TestGlobalIndexVersion0` / `TestGlobalIndexVersion1`: capability,
/// uniqueness, nullability and clustered handles jointly choose V0 or V1.
#[test]
fn global_index_version_selection_matches_go_compatibility_rules() {
    let _lock = GLOBAL_INDEX_SUPPORT_LOCK.lock().unwrap();
    let original = GetGlobalIndexV1Supported();
    let _guard = GlobalIndexSupportGuard(original);
    let nullable_table = TableInfo {
        Columns: vec![column("b", false)],
        ..Default::default()
    };

    SetGlobalIndexV1Supported(false);
    let mut non_unique = index(true, false, "b");
    set_global_index_version(&nullable_table, &mut non_unique);
    assert_eq!(non_unique.GlobalIndexVersion, GlobalIndexVersionLegacy);

    SetGlobalIndexV1Supported(true);
    set_global_index_version(&nullable_table, &mut non_unique);
    assert_eq!(non_unique.GlobalIndexVersion, GlobalIndexVersionV1);

    let mut nullable_unique = index(true, true, "b");
    set_global_index_version(&nullable_table, &mut nullable_unique);
    assert_eq!(nullable_unique.GlobalIndexVersion, GlobalIndexVersionV1);

    let required_table = TableInfo {
        Columns: vec![column("b", true)],
        ..Default::default()
    };
    let mut required_unique = index(true, true, "b");
    set_global_index_version(&required_table, &mut required_unique);
    assert_eq!(required_unique.GlobalIndexVersion, GlobalIndexVersionLegacy);

    let mut transitioning_table = required_table.clone();
    transitioning_table.Columns[0].SetFlag(NotNullFlag | PreventNullInsertFlag);
    let mut transitioning_unique = index(true, true, "b");
    set_global_index_version(&transitioning_table, &mut transitioning_unique);
    assert_eq!(
        transitioning_unique.GlobalIndexVersion,
        GlobalIndexVersionV1
    );

    let clustered_table = TableInfo {
        PKIsHandle: true,
        Columns: vec![column("b", false)],
        ..Default::default()
    };
    let mut clustered = index(true, false, "b");
    set_global_index_version(&clustered_table, &mut clustered);
    assert_eq!(clustered.GlobalIndexVersion, GlobalIndexVersionLegacy);
    drop(_guard);
    assert_eq!(GetGlobalIndexV1Supported(), original);
}

/// Go `TestUpdateIndexesResetsGlobalIndexVersion`: changing GLOBAL to LOCAL
/// always clears the stale version before subsequent DML uses the metadata.
#[test]
fn update_indexes_global_to_local_resets_the_version() {
    let _lock = GLOBAL_INDEX_SUPPORT_LOCK.lock().unwrap();
    let original = GetGlobalIndexV1Supported();
    let _guard = GlobalIndexSupportGuard(original);
    SetGlobalIndexV1Supported(true);
    let table = TableInfo {
        Columns: vec![column("b", false)],
        ..Default::default()
    };
    let mut changed = index(true, false, "b");
    set_global_index_version(&table, &mut changed);
    assert_eq!(changed.GlobalIndexVersion, GlobalIndexVersionV1);

    changed.Global = false;
    set_global_index_version(&table, &mut changed);
    assert_eq!(changed.GlobalIndexVersion, GlobalIndexVersionLegacy);
}

/// 验证各代 `GlobalIndexVersion` 经 `IndexInfo::Clone` 后仍保留。
#[test]
fn global_index_version_survives_the_real_metadata_clone_path() {
    for version in [
        GlobalIndexVersionLegacy,
        GlobalIndexVersionV1,
        GlobalIndexVersionV2,
    ] {
        let index = IndexInfo {
            Global: true,
            GlobalIndexVersion: version,
            ..Default::default()
        };
        let clone = index.Clone();
        assert!(clone.Global);
        assert_eq!(clone.GlobalIndexVersion, version);
    }
}

/// Go `TestGlobalUniqueIndexAfterValidatedExchange`: rows exchanged into a
/// partition can retain the same inner row ID as a row in another partition.
/// Global-index backfill must therefore compare both the physical partition ID
/// and the inner handle, while local indexes retain inner-handle equality.
#[test]
fn global_index_handle_equality_includes_the_backfill_partition() {
    let indexed = NewPartitionHandle(10, Box::new(IntHandle(1)));
    let raw_same_inner = IntHandle(1);

    assert!(global_index_handle_equal(
        false,
        20,
        &indexed,
        &raw_same_inner
    ));
    assert!(!global_index_handle_equal(
        true,
        20,
        &indexed,
        &raw_same_inner
    ));
    assert!(global_index_handle_equal(
        true,
        10,
        &indexed,
        &raw_same_inner
    ));

    let same_partition = NewPartitionHandle(10, Box::new(IntHandle(1)));
    let other_partition = NewPartitionHandle(20, Box::new(IntHandle(1)));
    assert!(global_index_handle_equal(
        true,
        99,
        &indexed,
        &same_partition
    ));
    assert!(!global_index_handle_equal(
        true,
        10,
        &indexed,
        &other_partition
    ));
}

/// Go `TestGlobalUniqueIndexDeleteGuardAfterValidatedExchange`: two rows can
/// retain the same inner `_tidb_rowid` after a validated partition exchange.
/// During ReadyToMerge, deleting p0 must preserve the normal global-unique
/// entry owned by p1; deleting p1 itself must remove it.
#[allow(non_snake_case)]
#[test]
fn TestGlobalUniqueIndexDeleteGuardAfterValidatedExchange() {
    for global_version in [GlobalIndexVersionLegacy, GlobalIndexVersionV1] {
        let store = CreateAnalyzeStatsStore();
        let domain = store.domain();
        let mut tk = TestKit::new(store);
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            "create table t (a int, c varchar(20) not null) \
             partition by range(a) (partition p0 values less than (10), \
             partition p1 values less than maxvalue)",
            Vec::new(),
        );
        tk.MustExec("insert into t values (1, 'x')", Vec::new());
        tk.MustExec("create table tx like t", Vec::new());
        tk.MustExec("alter table tx remove partitioning", Vec::new());
        tk.MustExec("insert into tx values (11, 'x')", Vec::new());
        tk.MustExec(
            "alter table t exchange partition p1 with table tx with validation",
            Vec::new(),
        );
        tk.MustQuery("select a, c, _tidb_rowid from t order by a", Vec::new())
            .Check(astersql_testkit::Rows(&["1 x 1", "11 x 1"]));

        let mut table = domain.table_by_name("test", "t").unwrap().as_ref().clone();
        let partition = table.GetPartitionInfo().unwrap();
        let p0_id = partition.GetPartitionIDByName("p0");
        let p1_id = partition.GetPartitionIDByName("p1");
        let c_offset = table
            .Columns
            .iter()
            .position(|column| column.Name.L == "c")
            .unwrap();
        let table_name = table.Name.clone();
        let table = domain
            .ddl_add_index(
                "test",
                "t",
                IndexInfo {
                    Name: NewCIStr("uk"),
                    Table: table_name,
                    Columns: vec![IndexColumn {
                        Name: NewCIStr("c"),
                        Offset: c_offset as isize,
                        Length: -1,
                        ..Default::default()
                    }],
                    State: SchemaState::WriteReorganization,
                    BackfillState: BackfillStateReadyToMerge,
                    Unique: true,
                    Global: true,
                    GlobalIndexVersion: global_version,
                    ..Default::default()
                },
            )
            .unwrap();
        let index = table
            .Indices
            .iter()
            .find(|index| index.Name.L == "uk")
            .unwrap();
        let indexed_values = vec![astersql_types::datum::NewStringDatum("x".to_owned())];
        let handle: Box<dyn Handle> = if global_version >= GlobalIndexVersionV1 {
            Box::new(NewPartitionHandle(p1_id, Box::new(IntHandle(1))))
        } else {
            Box::new(IntHandle(1))
        };
        let (index_key, distinct) = astersql_tablecodec::GenIndexKeyBorrowed(
            astersql_tablecodec::codec::NewEncoder(
                astersql_tablecodec::collate::NewCollationEnabled(),
            ),
            Some(astersql_tablecodec::time::UTC),
            &table,
            index,
            table.ID,
            indexed_values.clone(),
            Some(handle.as_ref()),
            None,
        )
        .unwrap();
        assert!(distinct);
        let index_value = astersql_tablecodec::GenIndexValuePortalBorrowed(
            astersql_tablecodec::collate::NewCollationEnabled(),
            Some(astersql_tablecodec::time::UTC),
            &table,
            index,
            false,
            true,
            false,
            indexed_values,
            handle.as_ref(),
            p1_id,
            Vec::new(),
            None,
        )
        .unwrap();
        domain.storage_handle().with_storage(|storage| {
            let mut txn = storage.Begin(&[]).unwrap();
            txn.Set(kv::Key(index_key.clone()), index_value.clone())
                .unwrap();
            txn.Commit(&kv::Context::default()).unwrap();
        });

        tk.MustExec("delete from t where a = 1", Vec::new());
        tk.MustQuery("select a, c from t order by a", Vec::new())
            .Check(astersql_testkit::Rows(&["11 x"]));
        domain.storage_handle().with_storage(|storage| {
            let snapshot = storage.GetSnapshot(storage.CurrentVersion("guard-p0").unwrap());
            let kept = snapshot
                .Get(&kv::Context::default(), kv::Key(index_key.clone()), &[])
                .unwrap();
            assert_eq!(kept.Value, index_value);
        });

        tk.MustExec("delete from t where a = 11", Vec::new());
        domain.storage_handle().with_storage(|storage| {
            let snapshot = storage.GetSnapshot(storage.CurrentVersion("guard-p1").unwrap());
            let error = snapshot
                .Get(&kv::Context::default(), kv::Key(index_key.clone()), &[])
                .unwrap_err();
            assert!(kv::IsErrNotFound(&error));
        });
        assert_ne!(p0_id, p1_id);
    }
}

/// Go `TestGlobalIndexTruncatePartitionMVIndexKeepTakeoverEntry`: truncate
/// cleanup checks every expanded MV-index element and keeps a key that a row in
/// a surviving partition takes over between partition batches.
#[allow(non_snake_case)]
#[test]
fn TestGlobalIndexTruncatePartitionMVIndexKeepTakeoverEntry() {
    let store = CreateAnalyzeStatsStore();
    let mut ddl = TestKit::new(store.clone());
    ddl.MustExec("use test", Vec::new());
    ddl.MustExec(
        "create table t (p int primary key, j json, \
         unique key m ((cast(j as unsigned array))) global) \
         partition by range(p) (partition p0 values less than (10), \
         partition p1 values less than (20), partition p2 values less than maxvalue)",
        Vec::new(),
    );
    ddl.MustExec(
        "insert into t values (1, '[100]'), (11, '[7, 8]')",
        Vec::new(),
    );

    let hook_ran = Arc::new(AtomicBool::new(false));
    let callback_ran = Arc::clone(&hook_ran);
    let callback_store = store.clone();
    let _hook = astersql_testkit_testfailpoint::enable_call(
        "github.com/pingcap/tidb/pkg/ddl/mockDMLExecution",
        move || {
            if callback_ran.swap(true, Ordering::SeqCst) {
                return;
            }
            // Go reaches this hook after DeleteOnly makes the old element key
            // eligible for takeover. The compact Rust runtime has no
            // intermediate partition schema state, so use real DML to remove
            // the old owner before inserting the surviving-partition owner.
            // Cleanup already captured the old element-7/8 entries and must
            // therefore reread ownership instead of blindly deleting key 7.
            let mut writer = TestKit::new(callback_store.clone());
            writer.MustExec("use test", Vec::new());
            writer.MustExec("delete from t where p = 11", Vec::new());
            writer.MustExec("insert into t values (21, '[7]')", Vec::new());
        },
    );

    ddl.MustExec("alter table t truncate partition p0, p1", Vec::new());
    assert!(hook_ran.load(Ordering::SeqCst));
    ddl.MustQuery("select p from t order by p", Vec::new())
        .Check(astersql_testkit::Rows(&["21"]));
    ddl.MustExec("admin check table t", Vec::new());
    ddl.MustQuery("select p from t where 7 member of (j)", Vec::new())
        .Check(astersql_testkit::Rows(&["21"]));
    let duplicate = ddl.ExecToErr("insert into t values (22, '[7]')");
    assert!(duplicate.to_string().contains("Duplicate entry"));
    ddl.MustExec("insert into t values (23, '[8]')", Vec::new());
    ddl.MustQuery("select p from t where 8 member of (j)", Vec::new())
        .Check(astersql_testkit::Rows(&["23"]));
    ddl.MustExec("admin check table t", Vec::new());

    ddl.MustExec(
        "create table t_cleanup (p int primary key, c int, j json, \
         unique key m (c, (cast(j as unsigned array))) global, \
         unique key g (c) global) partition by range(p) \
         (partition p0 values less than (10), partition p1 values less than maxvalue)",
        Vec::new(),
    );
    ddl.MustExec(
        "insert into t_cleanup values (1, 1, '[]'), (2, 2, null), \
         (3, 3, '[7, 7, 8]'), (11, 4, '[9]')",
        Vec::new(),
    );
    ddl.MustExec("alter table t_cleanup truncate partition p0", Vec::new());
    ddl.MustExec("admin check table t_cleanup", Vec::new());
    ddl.MustExec(
        "insert into t_cleanup values (12, 1, '[]'), (13, 2, null), \
         (14, 3, '[7, 8]')",
        Vec::new(),
    );
    ddl.MustQuery(
        "select p from t_cleanup where c = 3 and 7 member of (j)",
        Vec::new(),
    )
    .Check(astersql_testkit::Rows(&["14"]));
    ddl.MustExec("admin check table t_cleanup", Vec::new());
}
