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

// 任务状态流转写路径的单元测试。
//
// 覆盖取消/失败/回滚/成功、PauseTaskOnError 的 AffectedRows 竞争、
// ExtraParams 更新、ModifyTask 状态校验，以及 pause/resume 状态序列。

use crate::*;

#[test]
/// 串联 Cancel/Fail/Revert/Reverted/Succeed，校验目标 state 与 SQL 参数。
fn TestTaskState() {
    let manager = TaskManager::new();
    manager.push_result(vec![chunk::Row::new(vec![proto::TaskStateRunning.into()])]);
    manager.set_affected_rows(1);
    manager.CancelTask((), 9).unwrap();
    manager
        .FailTask((), 9, proto::TaskStateRunning, Error::new("boom"))
        .unwrap();
    manager
        .RevertTask((), 9, proto::TaskStateFailed, Error::new("retry"))
        .unwrap();
    manager.RevertedTask((), 9).unwrap();
    manager
        .SucceedTask(
            (),
            proto::Task {
                TaskBase: proto::TaskBase {
                    ID: 10,
                    ..proto::TaskBase::default()
                },
                Meta: b"summary".to_vec(),
                ..proto::Task::default()
            },
        )
        .unwrap();
    let calls = manager.calls();
    assert!(calls[0].sql.ends_with("where id = %? for update"));
    let calls = &calls[1..];
    assert_eq!(calls.len(), 5);
    assert_eq!(
        calls[0].args[0],
        Value::String(proto::TaskStateCancelling.into())
    );
    assert_eq!(
        calls[1].args[0],
        Value::String(proto::TaskStateFailed.into())
    );
    assert_eq!(
        calls[2].args[0],
        Value::String(proto::TaskStateReverting.into())
    );
    assert!(calls[4].sql.contains("step = %?"));
    assert_eq!(calls[4].args[1], Value::Int(proto::StepDone));
    assert_eq!(calls[4].args[2], Value::Bytes(b"summary".to_vec()));
}

#[test]
/// Go 的 error 接口允许 nil；回滚/失败决议状态写路径应保留这一公开契约。
fn task_state_error_transitions_accept_nil_error() {
    let manager = TaskManager::new();

    manager
        .RevertTask((), 9, proto::TaskStatePending, None)
        .unwrap();
    manager
        .AwaitingResolveTask((), 10, proto::TaskStateRunning, None)
        .unwrap();
    manager
        .FailTask((), 11, proto::TaskStatePending, None)
        .unwrap();
    manager.set_affected_rows(1);
    manager
        .PauseTaskOnError((), 12, proto::TaskStateRunning, proto::StepOne, None)
        .unwrap();

    for call in manager
        .calls()
        .into_iter()
        .filter(|call| call.sql.contains("error = %?"))
    {
        assert_eq!(call.args[1], Value::Bytes(Vec::new()));
    }
}

#[test]
/// AffectedRows=0 应返回 ErrTaskChanged；成功路径应清 subtask end_time。
fn TestPauseTaskOnError() {
    let manager = TaskManager::new();
    manager.set_affected_rows(0);
    assert_eq!(
        manager.PauseTaskOnError(
            (),
            7,
            proto::TaskStateRunning,
            proto::StepOne,
            Error::new("boom"),
        ),
        Err(ErrTaskChanged.into())
    );
    assert_eq!(manager.calls().len(), 1);

    let manager = TaskManager::new();
    manager.set_affected_rows(1);
    manager
        .PauseTaskOnError(
            (),
            7,
            proto::TaskStateRunning,
            proto::StepOne,
            Error::new("boom"),
        )
        .unwrap();
    let calls = manager.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].sql.contains("end_time = null"));
    assert_eq!(
        calls[1].args[3],
        Value::String(proto::SubtaskStateFailed.into())
    );
}

#[test]
/// 校验 ExtraParams（如 ManualRecovery、MaxRuntimeSlots）序列化为 JSON 写入。
fn TestUpdateTaskExtraParams() {
    let manager = TaskManager::new();
    manager
        .UpdateTaskExtraParams(
            (),
            12,
            proto::ExtraParams {
                ManualRecovery: true,
                PauseOnKVDiskFull: false,
                MaxRuntimeSlots: 5,
                TargetSteps: vec![2, 3],
                PrepareMode: 0,
            },
        )
        .unwrap();
    let calls = manager.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].args[1], Value::Int(12));
    match &calls[0].args[0] {
        Value::Json(value) => {
            assert!(value.contains("manual_recovery"));
            assert!(value.contains("max_runtime_slots"));
        }
        other => panic!("expected JSON, got {other:?}"),
    }
}

#[test]
/// 非法 PrevState 拒绝；合法路径写入 modify_params。
fn TestModifyTask() {
    let manager = TaskManager::new();
    let invalid = proto::ModifyParam {
        PrevState: proto::TaskStateFailed,
        Modifications: Vec::new(),
    };
    assert_eq!(
        manager.ModifyTaskByID((), 1, invalid),
        Err(ErrTaskStateNotAllow.into())
    );
    assert!(manager.calls().is_empty());

    manager.set_task_state(proto::TaskStateRunning);
    manager.set_affected_rows(1);
    manager
        .ModifyTaskByID(
            (),
            1,
            proto::ModifyParam {
                PrevState: proto::TaskStateRunning,
                Modifications: vec![proto::Modification {
                    Type: proto::ModifyRequiredSlots,
                    To: 6,
                }],
            },
        )
        .unwrap();
    let calls = manager.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].sql.contains("state = %?, modify_params = %?"));
}

#[test]
/// 校验 Pause→Paused→Resume→Resumed 四步状态参数顺序。
fn TestPauseAndResume() {
    let manager = TaskManager::new();
    manager.set_affected_rows(1);
    assert!(manager.PauseTask((), "task-1".into()).unwrap());
    manager.PausedTask((), 1).unwrap();
    assert!(manager.ResumeTask((), "task-1".into()).unwrap());
    manager.ResumedTask((), 1).unwrap();
    let calls = manager.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0].args[0],
        Value::String(proto::TaskStatePausing.into())
    );
    assert_eq!(
        calls[2].args[0],
        Value::String(proto::TaskStateResuming.into())
    );
    assert_eq!(
        calls[3].args[0],
        Value::String(proto::TaskStateRunning.into())
    );
}

#[test]
fn cancellation_error_recognizes_only_user_marker() {
    assert!(!IsCancelledErr(None));
    for (message, expected) in [
        ("some err", false),
        ("context canceled", false),
        ("cancelled by user", true),
        ("wrapped: cancelled by user: details", true),
    ] {
        assert_eq!(IsCancelledErr(Some(&Error::new(message))), expected);
    }
}

fn cancel_by_id_or_key(manager: &TaskManager, by_id: bool) -> Result<(), Error> {
    if by_id {
        manager.CancelTask((), 9)
    } else {
        manager.WithNewTxn((), |se| {
            manager.CancelTaskByKeySession((), se, "example".into())
        })
    }
}

#[test]
fn TestCancelTaskNonTerminalStatesAndSubtasks() {
    for (by_id, field, key) in [
        (true, "id", Value::Int(9)),
        (false, "task_key", Value::from("example")),
    ] {
        for state in [
            proto::TaskStatePending,
            proto::TaskStateRunning,
            proto::TaskStateAwaitingResolution,
            proto::TaskStatePaused,
        ] {
            let manager = TaskManager::new();
            manager.push_result(vec![chunk::Row::new(vec![state.into()])]);
            manager.set_affected_rows(1);
            cancel_by_id_or_key(&manager, by_id).unwrap();
            let calls = manager.calls();
            assert_eq!(calls.len(), 2);
            assert_eq!(
                calls[0].sql,
                format!("select state from mysql.tidb_global_task where {field} = %? for update")
            );
            assert_eq!(calls[0].args, vec![key.clone()]);
            assert_eq!(
                calls[1].sql,
                format!(
                    "update mysql.tidb_global_task set state = %?, state_update_time = CURRENT_TIMESTAMP() where {field} = %? and state = %?"
                )
            );
            assert_eq!(
                calls[1].args,
                vec![proto::TaskStateCancelling.into(), key.clone(), state.into()]
            );
        }

        for state in [
            proto::TaskStateCancelling,
            proto::TaskStateReverting,
            proto::TaskStateSucceed,
            proto::TaskStateReverted,
            proto::TaskStateFailed,
        ] {
            let manager = TaskManager::new();
            manager.push_result(vec![chunk::Row::new(vec![state.into()])]);
            cancel_by_id_or_key(&manager, by_id).unwrap();
            assert_eq!(manager.calls().len(), 1);
        }
        let manager = TaskManager::new();
        cancel_by_id_or_key(&manager, by_id).unwrap();
        assert_eq!(manager.calls().len(), 1);
        manager.push_result(vec![chunk::Row::new(vec![proto::TaskStatePaused.into()])]);
        manager.set_affected_rows(0);
        assert_eq!(
            cancel_by_id_or_key(&manager, by_id).unwrap_err(),
            ErrTaskChanged
        );
    }

    let manager = TaskManager::new();
    manager.set_affected_rows(1);
    manager.StartSubtask((), 11, ":4000".into()).unwrap();
    assert_eq!(manager.calls().len(), 1);
    let start = &manager.calls()[0];
    assert!(
        start
            .sql
            .ends_with("where id = %? and exec_id = %? and state = %?")
    );
    assert_eq!(
        start.args,
        vec![
            Value::from("running"),
            11.into(),
            ":4000".into(),
            "pending".into()
        ]
    );

    manager.set_affected_rows(0);
    manager.push_result(vec![]);
    manager.push_result(vec![chunk::Row::new(vec![
        proto::SubtaskStateRunning.into(),
    ])]);
    manager.StartSubtask((), 11, ":4000".into()).unwrap();
    let lookup = &manager.calls()[2];
    assert_eq!(
        lookup.sql,
        "select state from mysql.tidb_background_subtask where id = %? and exec_id = %?"
    );
    assert_eq!(lookup.args, vec![Value::Int(11), ":4000".into()]);
    manager.CancelSubtask((), ":4000".into(), 9).unwrap();
    for state in [
        proto::SubtaskStateCanceled,
        proto::SubtaskStatePaused,
        proto::SubtaskStateSucceed,
    ] {
        manager.push_result(vec![]);
        manager.push_result(vec![chunk::Row::new(vec![state.into()])]);
        assert_eq!(
            manager.StartSubtask((), 12, ":4000".into()).unwrap_err(),
            ErrSubtaskNotFound
        );
    }
    assert_eq!(
        manager.StartSubtask((), 11, ":4001".into()).unwrap_err(),
        ErrSubtaskNotFound
    );
}

#[test]
fn TestCancelTaskRejectsIntermediateStates() {
    for state in [
        proto::TaskStatePausing,
        proto::TaskStateResuming,
        proto::TaskStateModifying,
    ] {
        for by_id in [true, false] {
            let manager = TaskManager::new();
            manager.push_result(vec![chunk::Row::new(vec![state.into()])]);
            let err = cancel_by_id_or_key(&manager, by_id).unwrap_err();
            assert_eq!(err, ErrTaskStateNotAllow);
            assert!(
                err.to_string()
                    .contains(&format!("cannot cancel task in {state} state"))
            );
            assert_eq!(manager.calls().len(), 1);
        }
    }
}

#[test]
fn TestCancelPausedSubtasks() {
    let manager = TaskManager::new();
    manager.CancelPausedSubtasks((), 9).unwrap();
    let calls = manager.calls();
    assert_eq!(calls.len(), 1);
    // Only the task key and paused state constrain the update, across steps and executors.
    assert_eq!(
        calls[0].sql,
        "update mysql.tidb_background_subtask set state = %?, state_update_time = unix_timestamp(), end_time = CURRENT_TIMESTAMP() where task_key = %? and state = %?"
    );
    assert_eq!(
        calls[0].args,
        vec![Value::from("canceled"), "9".into(), "paused".into()]
    );
}

#[test]
fn cancel_task_locks_and_updates_in_one_transaction() {
    struct Backend {
        calls: Mutex<Vec<String>>,
        affected: u64,
    }
    impl SQLBackend for Backend {
        fn execute(&self, sql: &str, _: Vec<Value>) -> Result<SQLResult, Error> {
            self.calls.lock().unwrap().push(sql.to_owned());
            let rows = if sql.starts_with("select state") {
                vec![chunk::Row::new(vec![proto::TaskStatePaused.into()])]
            } else {
                vec![]
            };
            Ok(SQLResult {
                rows,
                affected_rows: self.affected,
            })
        }
    }
    for by_id in [true, false] {
        for affected in [0, 1] {
            let backend = Arc::new(Backend {
                calls: Mutex::new(Vec::new()),
                affected,
            });
            let manager = NewTaskManager(util::SessionPool::with_factory({
                let backend = backend.clone();
                move || Ok(sessionctx::Context::with_backend(backend.clone()))
            }));
            let result = cancel_by_id_or_key(&manager, by_id);
            let finish = if affected == 0 {
                assert_eq!(result.unwrap_err(), ErrTaskChanged);
                "rollback"
            } else {
                result.unwrap();
                "commit"
            };
            let calls = backend.calls.lock().unwrap();
            assert_eq!(calls.len(), 4);
            assert_eq!(calls[0], "begin");
            assert!(calls[1].ends_with("for update"));
            assert!(calls[2].starts_with("update mysql.tidb_global_task"));
            assert_eq!(calls[3], finish);
        }
    }
}
