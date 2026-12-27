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

// DDL executor 的单元测试模块。
//
// DDL（Data Definition Language，数据定义语言）指 CREATE/DROP/ALTER 等修改
// 数据库 schema（模式，即库表结构元数据）的语句。本模块验证 `crate::executor`
// 中简化实现的核心行为：
// - `DdlJobQueue`：DDL job（DDL 任务，代表一条待执行的 DDL 语句）队列的
//   插入、全量读取、迭代与按 job ID 排序的语义；
// - job 的可回滚性判断（rollbackable，指 DDL 执行中途失败时能否安全回退）；
// - truncate（清空表并更换 table ID）场景下表锁在新旧 table ID 之间的迁移。
//

use std::collections::BTreeMap;

use crate::executor::{
    CancelJobError, DdlAction, DdlJob, DdlJobQueue, JobBackend, JobState, ObjectState,
    SessionContext, SubmitResult, TableLockType, handle_lock_on_finish, handle_lock_on_submit,
    is_retryable_ddl_cancel_err,
};

/// 测试辅助函数：按给定 ID、动作类型和状态构造一个最小化的 `DdlJob`。
///
/// 为简化测试，schema_id 固定为 1，table_id 复用 job ID，其余字段取默认空值。
fn job(id: i64, action: DdlAction, state: JobState, schema_state: ObjectState) -> DdlJob {
    DdlJob {
        id,
        schema_id: 1,
        table_id: id,
        action,
        state,
        schema_state,
        multi_schema_revertible: false,
        query: String::new(),
        error: None,
        warnings: BTreeMap::new(),
        schema_version: 0,
        involving_schema: Vec::new(),
        args: BTreeMap::new(),
    }
}

/// 对应 Go 的 TestGetDDLJobs：验证每写入一个 job 后，全量读取（`all`）与
/// 迭代接口（`iter_until`）都能看到全部已插入的 job，且重复 ID 的插入会报错。
#[test]
fn ddl_job_queue_reads_every_inserted_job() {
    let mut queue = DdlJobQueue::default();
    let mut iterated = Vec::new();
    // 逐个插入 10 个 job，每次插入后都检查两种读取方式的可见数量。
    for id in 0..10 {
        queue
            .add(job(
                id,
                DdlAction::CreateTable,
                JobState::None,
                ObjectState::None,
            ))
            .unwrap();
        assert_eq!(id as usize + 1, queue.all().len());
        iterated.clear();
        // iter_until 的回调返回 true 表示提前终止迭代；
        // 这里所有 job 都处于 None 状态，因此会完整遍历队列。
        queue.iter_until(|job| {
            iterated.push(job.id);
            job.state != JobState::None
        });
        assert_eq!(id as usize + 1, iterated.len());
    }
    assert_eq!((0..10).collect::<Vec<_>>(), iterated);
    // 重复插入已存在的 job ID（9）应当失败。
    assert!(
        queue
            .add(job(
                9,
                DdlAction::CreateTable,
                JobState::None,
                ObjectState::None,
            ))
            .is_err()
    );
}

/// 对应 Go 的 TestGetDDLJobsIsSort：以乱序（先 drop、再 create、后 add-index）
/// 插入不同动作类型的 job，验证 `all()` 仍按 job ID 升序返回。
///
/// TiDB 中普通 DDL 与 add-index（加索引，代价高、单独排队）历史上分属不同队列，
/// 但对外读取时必须给出全局按 ID 排序的统一视图。
#[test]
fn ddl_job_queue_is_sorted_across_action_types() {
    let mut queue = DdlJobQueue::default();
    for id in 10..15 {
        queue
            .add(job(
                id,
                DdlAction::DropTable,
                JobState::None,
                ObjectState::None,
            ))
            .unwrap();
    }
    for id in 0..5 {
        queue
            .add(job(
                id,
                DdlAction::CreateTable,
                JobState::None,
                ObjectState::None,
            ))
            .unwrap();
    }
    for id in 5..10 {
        queue
            .add(job(
                id,
                DdlAction::AddIndex,
                JobState::None,
                ObjectState::None,
            ))
            .unwrap();
    }
    assert_eq!(
        (0..15).collect::<Vec<_>>(),
        queue.all().iter().map(|job| job.id).collect::<Vec<_>>()
    );
}

/// 对应 Go 的 TestIsJobRollbackable：表驱动地验证破坏性 DDL（drop index/schema/column）
/// 的可回滚性取决于 schema state（模式变更状态机中的阶段）。
///
/// 作业生命周期可以仍是 Running；真正决定 drop 类作业能否回滚的是独立的
/// schema state。进入 DeleteOnly 后数据删除已经开始，无法再安全回滚。
#[test]
fn destructive_job_rollbackability_matches_schema_state_transition() {
    let cases = [
        (DdlAction::DropIndex, ObjectState::None, true),
        (DdlAction::DropIndex, ObjectState::DeleteOnly, false),
        (DdlAction::DropSchema, ObjectState::DeleteOnly, false),
        (DdlAction::DropColumn, ObjectState::DeleteOnly, false),
        (DdlAction::DropSchema, ObjectState::Public, true),
        (DdlAction::DropColumn, ObjectState::Public, true),
        (DdlAction::DropIndex, ObjectState::Public, true),
    ];
    for (action, schema_state, expected) in cases {
        assert_eq!(
            expected,
            job(1, action, JobState::Running, schema_state).is_rollbackable()
        );
    }
}

#[test]
fn rollbackability_covers_go_action_specific_schema_states() {
    let cases = [
        (DdlAction::DropPrimaryKey, ObjectState::WriteOnly, false),
        (DdlAction::ModifyColumn, ObjectState::Public, false),
        (DdlAction::AddPartition, ObjectState::ReplicaOnly, true),
        (DdlAction::AddPartition, ObjectState::Public, false),
        (DdlAction::DropTable, ObjectState::None, false),
        (DdlAction::DropTable, ObjectState::Public, true),
        (DdlAction::TruncatePartition, ObjectState::WriteOnly, true),
        (DdlAction::TruncateTable, ObjectState::Public, false),
        (
            DdlAction::FlashbackCluster,
            ObjectState::WriteReorganization,
            false,
        ),
        (DdlAction::ReorganizePartition, ObjectState::Public, false),
        (DdlAction::CreateTable, ObjectState::Public, true),
    ];
    for (action, schema_state, expected) in cases {
        assert_eq!(
            expected,
            job(1, action, JobState::Synced, schema_state).is_rollbackable()
        );
    }

    let mut multi = job(
        1,
        DdlAction::MultiSchemaChange,
        JobState::Running,
        ObjectState::None,
    );
    assert!(!multi.is_rollbackable());
    multi.multi_schema_revertible = true;
    assert!(multi.is_rollbackable());
}

/// 对应 Go 的 TestHandleLockTable：验证 truncate table 场景下的表锁交接。
///
/// truncate 会为表分配新的 table ID（这里旧 ID 为 1、新 ID 为 2）。若会话持有
/// 旧表的锁，提交 job 时需先把锁复制到新 ID；DDL 成功则释放旧锁只留新锁，
/// 失败则回滚新锁、保留旧锁。
#[test]
fn truncate_lock_handoff_commits_or_rolls_back() {
    let mut session = SessionContext::default();
    // `locked_tables` 以 table ID 为键，模拟会话层当前持有的表锁集合。
    // 场景一：目标表本来就没有锁，提交与收尾都不应产生任何锁。
    handle_lock_on_submit(&mut session, 1, 2);
    assert!(session.locked_tables.is_empty());
    handle_lock_on_finish(&mut session, 1, 2, true);
    assert!(session.locked_tables.is_empty());

    // 场景二：DDL 成功。提交后新旧 ID 同时持锁，收尾时释放旧锁只保留新锁。
    session.locked_tables.insert(1, TableLockType::Read);
    handle_lock_on_submit(&mut session, 1, 2);
    assert_eq!(Some(&TableLockType::Read), session.locked_tables.get(&1));
    assert_eq!(Some(&TableLockType::Read), session.locked_tables.get(&2));
    handle_lock_on_finish(&mut session, 1, 2, true);
    assert!(!session.locked_tables.contains_key(&1));
    assert_eq!(Some(&TableLockType::Read), session.locked_tables.get(&2));

    // 场景三：DDL 失败（success 传 false）。应释放新 ID 的锁并保留旧锁。
    session.locked_tables.clear();
    session.locked_tables.insert(1, TableLockType::Write);
    handle_lock_on_submit(&mut session, 1, 2);
    handle_lock_on_finish(&mut session, 1, 2, false);
    assert_eq!(Some(&TableLockType::Write), session.locked_tables.get(&1));
    assert!(!session.locked_tables.contains_key(&2));
}

#[test]
fn ddl_cancel_retryability_matches_go_terminal_errors() {
    assert!(is_retryable_ddl_cancel_err(&CancelJobError::Temporary(
        "owner unavailable".into()
    )));
    for error in [
        CancelJobError::Finished,
        CancelJobError::CannotCancel,
        CancelJobError::NotFound,
    ] {
        assert!(!is_retryable_ddl_cancel_err(&error));
    }
}

#[derive(Default)]
struct RetryCancelBackend {
    job: Option<DdlJob>,
    cancel_attempts: usize,
}

impl JobBackend for RetryCancelBackend {
    fn submit(&mut self, job: &mut DdlJob) -> Result<SubmitResult, String> {
        job.id = 1;
        job.state = JobState::Running;
        self.job = Some(job.clone());
        Ok(SubmitResult {
            job_id: 1,
            merged: false,
        })
    }

    fn history_job(&mut self, _job_id: i64) -> Result<Option<DdlJob>, String> {
        Ok(self
            .job
            .as_ref()
            .filter(|job| job.state == JobState::Cancelled)
            .cloned())
    }

    fn current_job(&mut self, _job_id: i64) -> Result<Option<DdlJob>, String> {
        Ok(self.job.clone())
    }

    fn cancel(&mut self, _job_id: i64) -> Result<(), CancelJobError> {
        self.cancel_attempts += 1;
        if self.cancel_attempts == 1 {
            return Err(CancelJobError::Temporary("owner unavailable".into()));
        }
        let job = self.job.as_mut().expect("submitted job");
        job.state = JobState::Cancelled;
        job.error = Some("cancelled DDL job".into());
        Ok(())
    }
}

#[test]
fn killed_ddl_retries_transient_cancel_before_clearing_job_id() {
    let mut ddl = crate::executor::Executor::new(
        RetryCancelBackend::default(),
        std::time::Duration::from_millis(1),
    );
    let mut session = SessionContext {
        killed: true,
        ..Default::default()
    };
    let mut job = job(0, DdlAction::CreateTable, JobState::None, ObjectState::None);

    assert_eq!(
        Err(crate::executor::ExecutorError::JobFailed(
            "cancelled DDL job".into()
        )),
        ddl.do_ddl_job_wrapper(&mut session, &mut job)
    );
    assert_eq!(2, ddl.backend().cancel_attempts);
    assert_eq!(None, session.ddl_job_id);
}

#[test]
fn port_d1f1bd2b2a_restore_nonadjacent_partitions_by_id() {
    use astersql_meta_model::group_3::{ACTION_REORGANIZE_PARTITION, Job};
    use astersql_meta_model::{PartitionDefinition, PartitionInfo, SchemaState, TableInfo};
    let definition = |id| PartitionDefinition {
        ID: id,
        ..Default::default()
    };
    let mut table = TableInfo {
        Partition: Some(PartitionInfo {
            DDLState: SchemaState::DeleteReorganization,
            Definitions: [100, 10, 30, 101, 50, 102]
                .into_iter()
                .map(definition)
                .collect(),
            DroppingDefinitions: [20, 40].into_iter().map(definition).collect(),
            OriginalPartitionIDsOrder: vec![10, 20, 30, 40, 50],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut job = Job {
        tp: ACTION_REORGANIZE_PARTITION,
        ..Default::default()
    };
    crate::rollingback::convert_partition_metadata_to_rollback(&mut table, &mut job).unwrap();
    let pi = table.Partition.unwrap();
    assert_eq!(
        pi.Definitions.iter().map(|d| d.ID).collect::<Vec<_>>(),
        vec![10, 20, 30, 40, 50]
    );
    assert_eq!(pi.OriginalPartitionIDsOrder, vec![10, 20, 30, 40, 50]);
    assert_eq!(pi.Num, 5);
    assert_eq!(pi.DDLState, SchemaState::WriteReorganization);
}

#[test]
fn port_d1f1bd2b2a_restore_missing_id_preserves_definitions() {
    use astersql_meta_model::group_3::{ACTION_REORGANIZE_PARTITION, Job};
    use astersql_meta_model::{PartitionDefinition, PartitionInfo, SchemaState, TableInfo};
    let mut table = TableInfo {
        Partition: Some(PartitionInfo {
            DDLState: SchemaState::DeleteReorganization,
            Definitions: vec![PartitionDefinition {
                ID: 1,
                ..Default::default()
            }],
            DroppingDefinitions: vec![PartitionDefinition {
                ID: 3,
                ..Default::default()
            }],
            OriginalPartitionIDsOrder: vec![1, 2, 3],
            ..Default::default()
        }),
        ..Default::default()
    };
    let before = table.Partition.as_ref().unwrap().Definitions.clone();
    let mut job = Job {
        tp: ACTION_REORGANIZE_PARTITION,
        ..Default::default()
    };
    assert!(
        crate::rollingback::convert_partition_metadata_to_rollback(&mut table, &mut job)
            .unwrap_err()
            .contains("missing partition ID 2")
    );
    assert_eq!(
        serde_json::to_value(&table.Partition.as_ref().unwrap().Definitions).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

#[test]
fn port_d1f1bd2b2a_validation_preserves_owned_requests() {
    use crate::partition::*;
    let original = PartitionInfo {
        partition_type: PartitionType::List,
        definitions: vec![PartitionDefinition {
            name: "p0".into(),
            in_values: vec![vec![PartitionValue::Int(1)]],
            ..Default::default()
        }],
        ..Default::default()
    };
    let request = PartitionInfo {
        partition_type: PartitionType::List,
        definitions: vec![
            PartitionDefinition {
                name: "p1".into(),
                in_values: vec![vec![PartitionValue::Int(2)]],
                ..Default::default()
            },
            PartitionDefinition {
                name: "p2".into(),
                in_values: vec![vec![PartitionValue::Int(2)]],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let before = (original.clone(), request.clone());
    assert_eq!(
        check_add_partition_value(&original, &request),
        Err(PartitionError::DuplicateListValue(vec![
            PartitionValue::Int(2)
        ]))
    );
    assert_eq!((original.clone(), request.clone()), before);
    let mut cloned = request.clone();
    cloned.definitions[0].in_values[0][0] = PartitionValue::Int(99);
    cloned.definitions[1].in_values[0] = vec![PartitionValue::Int(100)];
    assert_eq!(request, before.1);
    let range = vec![PartitionDefinition {
        less_than: vec![PartitionValue::Int(10)],
        ..Default::default()
    }];
    let mut cloned = range.clone();
    cloned[0].less_than[0] = PartitionValue::Int(20);
    assert_eq!(range[0].less_than, vec![PartitionValue::Int(10)]);
}

#[test]
fn port_d1f1bd2b2a_truncate_returns_request_id_order() {
    use crate::partition::*;
    let mut table = PartitionedTableInfo {
        partition: Some(PartitionInfo {
            definitions: vec![
                PartitionDefinition {
                    id: 10,
                    name: "p0".into(),
                    ..Default::default()
                },
                PartitionDefinition {
                    id: 20,
                    name: "p1".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
        ..Default::default()
    };
    let (old, new) = truncate_table_partitions(&mut table, &[20, 10], &[200, 100]).unwrap();
    assert_eq!(old.iter().map(|d| d.id).collect::<Vec<_>>(), vec![20, 10]);
    assert_eq!(new.iter().map(|d| d.id).collect::<Vec<_>>(), vec![200, 100]);
    assert_eq!(
        table
            .partition
            .unwrap()
            .definitions
            .iter()
            .map(|d| d.id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
}

#[test]
fn test_lock_tables_commit_2a6eb11() {
    use crate::executor::{
        ColumnInfo, Executor, ExecutorError, Ident, MemoryJobBackend, OnExist, TableInfo,
    };

    struct Restore(astersql_config::Config);
    impl Drop for Restore {
        fn drop(&mut self) {
            astersql_config::store_global_config(self.0.clone());
        }
    }
    let _restore = Restore((*astersql_config::get_global_config()).clone());
    let mut ddl = Executor::new(MemoryJobBackend::default(), std::time::Duration::ZERO);
    let mut session = SessionContext::default();
    let target = Ident::new("test", "target");
    let source = Ident::new("test", "source");
    let table = |name| TableInfo::new(name, vec![ColumnInfo::integer("a")]);
    ddl.create_schema(&mut session, "test", &[], None, OnExist::Error)
        .unwrap();
    let id = ddl
        .create_table(&mut session, "test", table("target"), OnExist::Error)
        .unwrap();
    ddl.create_table(&mut session, "test", table("source"), OnExist::Error)
        .unwrap();
    ddl.lock_tables(&mut session, &[(target.clone(), TableLockType::Write)])
        .unwrap();
    let before = ddl.backend().history().len();
    astersql_config::update_global(|config| config.maintenance_mode = true);
    let lock = ddl.lock_tables(&mut session, &[(source.clone(), TableLockType::Write)]);
    if astersql_config_kerneltype::IsClassic() {
        lock.unwrap();
        ddl.unlock_tables(&mut session).unwrap();
        return;
    }
    assert_eq!(lock, Err(ExecutorError::MaintenanceMode));
    assert_eq!(
        session.locked_tables,
        BTreeMap::from([(id, TableLockType::Write)])
    );
    assert_eq!(
        ddl.schemas["test"].tables["target"].table_lock,
        Some(TableLockType::Write)
    );
    assert_eq!(ddl.schemas["test"].tables["source"].table_lock, None);
    let mut pending = job(0, DdlAction::CreateTable, JobState::None, ObjectState::None);
    let error = ddl
        .do_ddl_job_wrapper(&mut session, &mut pending)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "[executor:8277]During the maintenance window, DDL is currently unavailable. It will be available after maintenance finishes"
    );
    assert_eq!(pending.id, 0);
    assert_eq!(session.ddl_job_id, None);
    assert_eq!(
        ddl.add_column(&mut session, &target, ColumnInfo::integer("b"), None, false),
        Err(ExecutorError::MaintenanceMode)
    );
    assert_eq!(ddl.schemas["test"].tables["target"].columns.len(), 1);
    assert_eq!(ddl.backend().history().len(), before);
    ddl.unlock_tables(&mut session).unwrap();
    assert!(session.locked_tables.is_empty());
    assert_eq!(ddl.schemas["test"].tables["target"].table_lock, None);
    assert_eq!(
        ddl.backend().history().last().unwrap().action,
        DdlAction::UnlockTable
    );
    assert_eq!(
        ddl.lock_tables(&mut session, &[(target.clone(), TableLockType::Write)]),
        Err(ExecutorError::MaintenanceMode)
    );
    assert!(session.locked_tables.is_empty());
    session.in_restricted_sql = true;
    ddl.add_column(&mut session, &target, ColumnInfo::integer("b"), None, false)
        .unwrap();
    session.in_restricted_sql = false;
    astersql_config::update_global(|config| config.maintenance_mode = false);
    ddl.drop_table(&mut session, &target, false, false).unwrap();
    assert!(!ddl.table_exists(&target));
}
