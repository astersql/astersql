// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

// task_table 模块基础单元测试：常量、错误序列化与分批。

use crate::*;
use std::cell::RefCell;
use std::sync::Mutex;

/// 保护全局 TxnTotalSizeLimit / maxSubtaskBatchSize 的测试互斥锁。
static LIMIT_LOCK: Mutex<()> = Mutex::new(());

#[test]
/// 冒烟：空调用记录、保留天数与列清单包含关键字段。
fn TestMain() {
    let manager = TaskManager::new();
    assert!(manager.calls().is_empty());
    assert_eq!(defaultSubtaskKeepDays, 14);
    assert!(TaskColumns.contains("modify_params"));
    assert!(SubtaskColumns.contains("summary"));
}

#[test]
/// 校验 PingCAP/普通 Error 序列化后的 message、rfccode、code。
fn TestSerializeErr() {
    assert!(serializeErrOption(None).is_empty());
    let pingcap = Error::pingcap("annotated err: inner", "DXF:Err", 123);
    let value: serde_json::Value =
        serde_json::from_slice(&serializeErr(pingcap)).expect("serialized error JSON");
    assert_eq!(value["message"], "annotated err: inner");
    assert_eq!(value["rfccode"], "DXF:Err");
    assert_eq!(value["code"], 123);

    let ordinary = Error::new("ordinary");
    let value: serde_json::Value =
        serde_json::from_slice(&serializeErr(ordinary)).expect("serialized ordinary error");
    assert_eq!(value["message"], "ordinary");
    assert_eq!(value["rfccode"], "");
}

#[test]
/// 校验按大小分批及超大首条不成空批。
fn TestSplitSubtasks() {
    let _guard = LIMIT_LOCK.lock().unwrap();
    let manager = TaskManager::for_test(8);
    let subtasks = (0..10)
        .map(|id| proto::Subtask::for_test(id, vec![0; 100]))
        .collect::<Vec<_>>();

    setTxnTotalSizeLimitForTest(100 * 1024 * 1024);
    setMaxSubtaskBatchSizeForTest(300);
    let batches = manager.splitSubtasks(subtasks);
    assert_eq!(batches.len(), 4);
    assert_eq!(ids(&batches[0]), vec![0, 1, 2]);
    assert_eq!(ids(&batches[1]), vec![3, 4, 5]);
    assert_eq!(ids(&batches[2]), vec![6, 7, 8]);
    assert_eq!(ids(&batches[3]), vec![9]);

    setTxnTotalSizeLimitForTest(300);
    let batches = manager.splitSubtasks(vec![
        proto::Subtask::for_test(11, vec![0; 301]),
        proto::Subtask::for_test(12, vec![0; 1]),
    ]);
    assert_eq!(
        batches.len(),
        2,
        "oversized first item must not create an empty batch"
    );
    assert_eq!(ids(&batches[0]), vec![11]);
    assert_eq!(ids(&batches[1]), vec![12]);
}

#[test]
/// Go 的 defer 会在切步动作（含 subtask 插入）结束后才恢复查询内存配额。
fn TestRunWithRestoredSystemVar() {
    let events = RefCell::new(Vec::new());
    let result = runWithRestoredSystemVar(
        |value| {
            events.borrow_mut().push(value);
            Ok(())
        },
        "raised".into(),
        "original".into(),
        || {
            events.borrow_mut().push("action".into());
            Err::<(), _>(Error::new("insert failed"))
        },
    );

    assert_eq!(result.unwrap_err().to_string(), "insert failed");
    assert_eq!(events.into_inner(), vec!["raised", "action", "original"]);
}

/// 提取子任务 ID。
fn ids(subtasks: &[proto::Subtask]) -> Vec<i64> {
    subtasks.iter().map(|subtask| subtask.ID).collect()
}

#[test]
fn task_service_manager_routes_actual_kernel_and_keyspace() {
    let _guard = LIMIT_LOCK.lock().unwrap();
    struct Restore(astersql_config::Config);
    impl Drop for Restore {
        fn drop(&mut self) {
            astersql_config::store_global_config(self.0.clone());
        }
    }
    let _restore = Restore((*astersql_config::get_global_config()).clone());
    let mut actual = _restore.0.clone();
    actual.keyspace_name = "user-keyspace".into();
    astersql_config::store_global_config(actual.clone());
    assert_eq!(
        kerneltype::IsNextGen(),
        astersql_config_kerneltype::IsNextGen()
    );
    assert_eq!(config::GetGlobalKeyspaceName(), "user-keyspace");
    let local = TaskManager::new();
    let service = TaskManager::new();
    SetTaskManager(local.clone());
    SetDXFSvcTaskMgr(service.clone());
    GetDXFSvcTaskMgr()
        .unwrap()
        .ExecuteSQLWithNewSession((), "select 1", vec![])
        .unwrap();
    assert_eq!(
        local.calls().len(),
        usize::from(!astersql_config_kerneltype::IsNextGen())
    );
    assert_eq!(
        service.calls().len(),
        usize::from(astersql_config_kerneltype::IsNextGen())
    );
    actual.keyspace_name = keyspace::System.into();
    astersql_config::store_global_config(actual);
    GetDXFSvcTaskMgr()
        .unwrap()
        .ExecuteSQLWithNewSession((), "select 2", vec![])
        .unwrap();
    assert_eq!(
        local.calls().len(),
        1 + usize::from(!astersql_config_kerneltype::IsNextGen())
    );
}

fn batch_plan(count: i32, size: usize, host: &str) -> Vec<proto::Subtask> {
    (1..=count)
        .map(|ordinal| proto::Subtask {
            SubtaskBase: proto::SubtaskBase {
                TaskID: 42,
                Step: 1,
                Ordinal: ordinal,
                ExecID: host.into(),
                Type: proto::TaskTypeExample,
                Concurrency: 11,
                ..Default::default()
            },
            Meta: vec![ordinal as u8; size],
            ..Default::default()
        })
        .collect()
}

fn switch_batch(manager: &TaskManager, plan: Vec<proto::Subtask>) -> Result<(), Error> {
    let mut task = proto::Task::default();
    task.ID = 42;
    task.State = proto::TaskStatePending;
    task.Step = proto::StepInit;
    task.Meta = vec![1, 2, 3];
    manager.SwitchTaskStepInBatch((), task, proto::TaskStateRunning, 1, plan)
}

#[test]
fn test_switch_task_step_in_batch() {
    let manager = TaskManager::new();
    let count = |n| vec![chunk::Row::new(vec![Value::Int(n)])];
    let row = |n, id: &str| chunk::Row::new(vec![Value::Int(n), Value::String(id.into())]);
    manager.push_result(count(1));
    manager.push_result(vec![]); // insert remaining rows
    manager.push_result(count(1)); // lock task
    manager.push_result(vec![
        row(1, ":4001"),
        row(2, ":4000"),
        row(0, "bad"),
        row(4, "bad"),
    ]);
    switch_batch(&manager, batch_plan(3, 1, ":4000")).unwrap();
    let calls = manager.calls();
    assert_eq!(calls.len(), 6);
    assert!(calls[1].sql.starts_with("insert into"));
    assert_eq!(calls[1].args.len(), 16);
    assert_eq!(calls[1].args[7], Value::Int(2));
    assert_eq!(calls[1].args[15], Value::Int(3));
    assert!(
        calls[2]
            .sql
            .ends_with("where id = %? and state = %? and step = %? for update")
    );
    assert!(calls[3].sql.ends_with("and state = %? for update"));
    assert_eq!(
        calls[3].args,
        vec![
            Value::String("42".into()),
            Value::Int(1),
            Value::String("pending".into())
        ]
    );
    assert!(calls[4].sql.ends_with("and ordinal = %? and state = %?"));
    assert_eq!(
        calls[4].args,
        vec![
            Value::String(":4000".into()),
            Value::String("42".into()),
            Value::Int(1),
            Value::Int(1),
            Value::String("pending".into())
        ]
    );
    assert!(
        calls[5]
            .sql
            .starts_with("update mysql.tidb_global_task set state")
    );
    manager.push_result(count(3));
    manager.push_result(vec![]);
    switch_batch(&manager, batch_plan(3, 1, ":4001")).unwrap();
    assert_eq!(
        manager.calls().len(),
        8,
        "stale scheduler must stop after task lock"
    );
    manager.push_result(count(4));
    assert!(switch_batch(&manager, batch_plan(3, 1, ":4000")).is_err());
}

#[test]
fn test_switch_task_step_in_batch_snapshot_overlap() {
    let _guard = LIMIT_LOCK.lock().unwrap();
    struct Restore(u64, usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            setTxnTotalSizeLimitForTest(self.0);
            setMaxSubtaskBatchSizeForTest(self.1);
        }
    }
    let _restore = Restore(
        kv::TxnTotalSizeLimit::Load(),
        maxSubtaskBatchSize.load(Ordering::SeqCst),
    );
    setTxnTotalSizeLimitForTest(128 * 1024);
    setMaxSubtaskBatchSizeForTest(16 * 1024 * 1024);
    #[derive(Default)]
    struct State {
        hosts: Vec<String>,
        commits: Vec<Vec<i64>>,
        committed: usize,
        switched: bool,
    }
    struct Snapshot(Mutex<State>);
    impl SQLBackend for Snapshot {
        fn execute(&self, sql: &str, args: Vec<Value>) -> Result<SQLResult, Error> {
            let mut state = self.0.lock().unwrap();
            let mut rows = vec![];
            if sql.starts_with("select count") {
                rows.push(chunk::Row::new(vec![Value::Int(3)]));
            } else if sql == "begin" {
                state.commits.push(vec![]);
                // A different scheduler commits after BEGIN, before the first locking read.
                if state.commits.len() == 1 {
                    state.hosts[0] = ":4001".into();
                }
            } else if sql.starts_with("select 1 ") {
                assert!(sql.ends_with("for update"));
                rows.push(chunk::Row::new(vec![Value::Int(1)]));
            } else if sql.starts_with("select ordinal") {
                assert!(sql.ends_with("for update"));
                rows = state
                    .hosts
                    .iter()
                    .enumerate()
                    .map(|(i, id)| {
                        chunk::Row::new(vec![Value::Int(i as i64 + 1), Value::String(id.clone())])
                    })
                    .collect();
            } else if sql.starts_with("update mysql.tidb_background_subtask") {
                let (Value::String(host), Value::Int(ordinal)) = (&args[0], &args[3]) else {
                    panic!("invalid reassignment")
                };
                state.hosts[*ordinal as usize - 1] = host.clone();
                state.commits.last_mut().unwrap().push(*ordinal);
            } else if sql.starts_with("update mysql.tidb_global_task") {
                assert_eq!(state.hosts, [":4000"; 3]);
                state.switched = true;
            } else {
                assert_eq!(sql, "commit");
                state.committed += 1;
            }
            Ok(SQLResult {
                rows,
                affected_rows: 1,
            })
        }
    }
    let backend = Arc::new(Snapshot(Mutex::new(State {
        hosts: vec![":4000".into(), ":4001".into(), ":4001".into()],
        ..Default::default()
    })));
    let manager = NewTaskManager(util::SessionPool::new(sessionctx::Context::with_backend(
        backend.clone(),
    )));
    switch_batch(&manager, batch_plan(3, 70 * 1024, ":4000")).unwrap();
    let state = backend.0.lock().unwrap();
    assert!(state.switched);
    assert_eq!(state.committed, 3);
    assert_eq!(state.commits, vec![vec![1], vec![2], vec![3]]);
}

#[test]
fn test_switch_task_step_in_batch_serializes_schedulers() {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    // Model the task row lock with two sessions. The loser enters its locking
    // read while the winner is still reconciling, then sees the new task step.
    struct Session {
        winner: bool,
        signal: Sender<()>,
        wait: Mutex<Receiver<()>>,
        writes: Arc<Mutex<Vec<String>>>,
    }
    impl SQLBackend for Session {
        fn execute(&self, sql: &str, args: Vec<Value>) -> Result<SQLResult, Error> {
            let wait = || {
                self.wait
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
            };
            let mut rows = vec![];
            if sql.starts_with("select count") {
                rows.push(chunk::Row::new(vec![Value::Int(1)]));
            } else if sql.starts_with("select 1 ") {
                assert!(sql.ends_with("for update"));
                self.signal.send(()).unwrap();
                if self.winner {
                    rows.push(chunk::Row::new(vec![Value::Int(1)]));
                } else {
                    wait();
                }
            } else if sql.starts_with("select ordinal") {
                assert!(self.winner);
                wait();
                rows.push(chunk::Row::new(vec![
                    Value::Int(1),
                    Value::String(":4001".into()),
                ]));
            } else if sql.starts_with("update mysql.tidb_background_subtask") {
                assert!(self.winner);
                assert_eq!(args[0], Value::String(":4000".into()));
                self.writes.lock().unwrap().push("reassign".into());
            } else if sql.starts_with("update mysql.tidb_global_task") {
                assert!(self.winner);
                self.writes.lock().unwrap().push("advance".into());
            } else if sql == "commit" && self.winner {
                self.writes.lock().unwrap().push("commit".into());
                self.signal.send(()).unwrap();
            } else {
                assert!(matches!(sql, "begin" | "commit"));
            }
            Ok(SQLResult {
                rows,
                affected_rows: 1,
            })
        }
    }
    let (winner_tx, winner_rx) = channel();
    let (loser_tx, loser_rx) = channel();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let session = |winner, signal, wait| {
        NewTaskManager(util::SessionPool::new(sessionctx::Context::with_backend(
            Arc::new(Session {
                winner,
                signal,
                wait: Mutex::new(wait),
                writes: writes.clone(),
            }),
        )))
    };
    std::thread::scope(|scope| {
        let loser = scope.spawn(|| {
            winner_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            switch_batch(
                &session(false, loser_tx, winner_rx),
                batch_plan(1, 1, ":4001"),
            )
            .unwrap();
        });
        switch_batch(
            &session(true, winner_tx, loser_rx),
            batch_plan(1, 1, ":4000"),
        )
        .unwrap();
        loser.join().unwrap();
    });
    assert_eq!(*writes.lock().unwrap(), ["reassign", "advance", "commit"]);
}
