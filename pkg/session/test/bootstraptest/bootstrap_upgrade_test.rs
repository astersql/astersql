// Copyright 2026 AsterSQL.
// Copyright 2022 PingCAP, Inc.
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

// Bootstrap 升级路径的 mock 运行时测试。
//
// 通过录制 SQL 与 sleep 的假运行时，验证 `mockSimpleUpgradeToVerLatest` 在版本前进时
// 只执行一次真实 schema 迁移序列；版本已是最新时不再重复执行。

use std::sync::atomic::Ordering;
use std::time::Duration;

use astersql_session::mock_bootstrap::{
    BaseCallback, Callback, MockBootstrapRuntime, MockSimpleUpgradeToVerLatest, MockUpgradeAction,
    CaptureMockBootstrapStateForTest, MockUpgradeFlags, MockUpgradeToVerLatestKind,
    RegisterMockUpgradeFlag, WithMockUpgrade, addMockBootstrapVersionForTest, allDDLs,
    mockSimpleUpgradeToVerLatest, mockUpgradeToVerLatest, modifyBootstrapVersionForTest,
};

/// 录制升级过程中执行的 SQL 与 sleep 调用，供断言迁移序列。
#[derive(Default)]
struct RecordingRuntime {
    /// 按调用顺序记录的 SQL 文本。
    sql: Vec<String>,
    /// 按调用顺序记录的 sleep 时长。
    sleeps: Vec<Duration>,
}

impl MockBootstrapRuntime for RecordingRuntime {
    type Error = String;

    fn execute_sql(&mut self, sql: &str) -> Result<(), Self::Error> {
        self.sql.push(sql.to_owned());
        Ok(())
    }

    fn sleep(&mut self, duration: Duration) {
        self.sleeps.push(duration);
    }
}

/// 验证从旧版本升到最新时执行固定 SQL 序列，且同版本再次调用不再追加 SQL。
#[test]
fn simple_upgrade_executes_real_schema_transition_sequence_once() {
    let mut runtime = RecordingRuntime::default();
    mockSimpleUpgradeToVerLatest(&mut runtime, &mut BaseCallback, 1, 2).unwrap();
    assert_eq!(runtime.sql.len(), 4);
    assert_eq!(runtime.sql[0], "use mysql");
    assert!(runtime.sql[2].contains("mayNullCol"));
    assert!(runtime.sleeps.is_empty());
    // 版本已是最新（from==to）时不应再次执行迁移 SQL。
    let before = runtime.sql.len();
    mockSimpleUpgradeToVerLatest(&mut runtime, &mut BaseCallback, 2, 2).unwrap();
    assert_eq!(runtime.sql.len(), before);
}

/// 对应 Go `TestUpgradeVersionMockLatest`：完整 mock 升级必须执行准备 DDL、全部升级 DDL，
/// 并在每条迁移语句后等待固定间隔。
#[test]
fn full_upgrade_executes_every_schema_transition_and_sleeps_between_steps() {
    let mut runtime = RecordingRuntime::default();
    mockUpgradeToVerLatest(&mut runtime, &mut BaseCallback, 1, 2).unwrap();

    // FULL_SETUP_SQL is intentionally private; the eleven setup statements are part of the
    // Go mock contract and allDDLs remains the authoritative public transition list.
    assert_eq!(runtime.sql.len(), 11 + allDDLs.len());
    assert_eq!(runtime.sleeps.len(), allDDLs.len());
    assert_eq!(runtime.sleeps[0], Duration::from_millis(20));
    assert_eq!(runtime.sql[0], "use mysql");
    assert_eq!(runtime.sql.last().unwrap(), allDDLs.last().unwrap());

    let sql_count = runtime.sql.len();
    mockUpgradeToVerLatest(&mut runtime, &mut BaseCallback, 2, 2).unwrap();
    assert_eq!(runtime.sql.len(), sql_count);
    assert_eq!(runtime.sleeps.len(), allDDLs.len());
}

#[derive(Default)]
struct CountingCallback {
    before: usize,
    on: usize,
    after: usize,
}

impl Callback for CountingCallback {
    fn OnBootstrapBefore(&mut self) {
        self.before += 1;
    }

    fn OnBootstrap(&mut self) {
        self.on += 1;
    }

    fn OnBootstrapAfter(&mut self) {
        self.after += 1;
    }
}

/// 对应 Go mock upgrade callback：before/each-step/after 的生命周期顺序不能被吞掉。
#[test]
fn full_upgrade_preserves_callback_lifecycle() {
    let mut runtime = RecordingRuntime::default();
    let mut callback = CountingCallback::default();
    mockUpgradeToVerLatest(&mut runtime, &mut callback, 1, 2).unwrap();

    assert_eq!(callback.before, 0);
    assert_eq!(callback.on, allDDLs.len());
    assert_eq!(callback.after, 1);
}

/// 对应 Go `TestUpgradeVersionWithUpgradeHTTPOp` 的 mock 版本接线：开启开关后，
/// 版本改写和新增升级函数必须同时发生；测试结束恢复全局开关，避免串扰其他测试。
#[test]
fn mock_upgrade_flag_rewrites_latest_version_and_appends_action() {
    let mut flags = MockUpgradeFlags::default();
    let mut current = 20;

    // Go `addMockBootstrapVersionForTest` returns the original function list unchanged when
    // `WithMockUpgrade` is disabled, and version rewriting is likewise a no-op.
    modifyBootstrapVersionForTest(20, 15, &mut current, 99);
    let mut callback = CountingCallback::default();
    let functions = addMockBootstrapVersionForTest(&mut callback, &mut current, 99, &[]);
    assert_eq!(current, 20);
    assert!(functions.is_empty());
    assert_eq!(callback.before, 0);

    let cleanup = CaptureMockBootstrapStateForTest(current, &functions);
    let kind = MockUpgradeToVerLatestKind.load(Ordering::SeqCst);
    // Go `TestUpgradeVersionWithUpgradeHTTPOp` explicitly selects the simple mock action.
    RegisterMockUpgradeFlag(&mut flags, true);
    MockUpgradeToVerLatestKind.store(MockSimpleUpgradeToVerLatest, Ordering::SeqCst);
    modifyBootstrapVersionForTest(20, 15, &mut current, 99);
    assert_eq!(current, 99);

    let mut functions = addMockBootstrapVersionForTest(&mut callback, &mut current, 99, &functions);
    assert_eq!(current, 99);
    assert_eq!(callback.before, 1);
    assert_eq!(functions.len(), 1);
    assert_eq!(functions[0].version, 99);
    assert_eq!(functions[0].action, MockUpgradeAction::Simple);
    assert!(WithMockUpgrade.load(Ordering::SeqCst));

    cleanup(&mut current, &mut functions, &mut flags);
    assert_eq!(current, 20);
    assert!(functions.is_empty());
    assert!(!flags.with_mock_upgrade);
    assert_eq!(MockUpgradeToVerLatestKind.load(Ordering::SeqCst), kind);
    assert!(!WithMockUpgrade.load(Ordering::SeqCst));
}

#[test]
#[allow(non_snake_case)]
fn TestUpgradeVersionMockLatest() {
    use astersql_ddl::{
        ddl::{Ddl, StartMode},
        job_scheduler::JobScheduler,
        job_worker::{JobWorker, WorkerType},
    };
    use astersql_kv as kv;
    use astersql_session::{
        bootstrap::CreateBootstrapUpgradeTestSession,
        runtime::{BootstrapCanonicalDomainWithDDL, CreateUnbootstrappedRootSessionForTest},
        testutil::{MustExec, MustExecToRecodeSet},
    };
    use astersql_sessionctx_vardef::{IsMDLEnabled, SetEnableMDL};
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SetEnableMDL(self.0);
        }
    }
    let _restore = Restore(IsMDLEnabled());
    let (tx, rx) = std::sync::mpsc::channel();
    let waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let armed = waiting.clone();
    let dispatch = tx.clone();
    let _start = astersql_testkit_testfailpoint::enable_value_call(
        "github.com/pingcap/tidb/pkg/ddl/beforeDDLStart",
        move |mode| {
            tx.send((mode.to_owned(), IsMDLEnabled())).unwrap();
            armed.store(true, Ordering::SeqCst);
        },
    );
    let _dispatch = astersql_testkit_testfailpoint::enable_call(
        "github.com/pingcap/tidb/pkg/ddl/beforeLoadAndDeliverJobs",
        move || {
            if waiting.swap(false, Ordering::SeqCst) {
                dispatch
                    .send(("dispatch".to_owned(), IsMDLEnabled()))
                    .unwrap();
            }
        },
    );
    let start = |mode: StartMode| {
        let mut ddl = Ddl::new("bootstrap", []);
        ddl.options.store = Some("mock".into());
        ddl.start(mode).unwrap();
        let mut scheduler = JobScheduler::new(
            JobWorker::new(WorkerType::General),
            JobWorker::new(WorkerType::AddIndex),
        );
        scheduler.on_become_owner();
        scheduler.schedule().unwrap();
        Ok((ddl, scheduler))
    };
    let check = |mode: &str, enabled: bool| {
        for phase in [mode, "dispatch"] {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(10)).unwrap(),
                (phase.to_owned(), enabled)
            );
        }
    };
    let (domain, _) = CreateUnbootstrappedRootSessionForTest().unwrap();
    SetEnableMDL(false);
    BootstrapCanonicalDomainWithDDL(domain.clone(), start).unwrap();
    check("Bootstrap", true);
    check("Normal", true);
    domain.close();
    if astersql_config_kerneltype::IsNextGen() {
        return;
    }
    for state in [Some(true), Some(false), None] {
        let (domain, session) = CreateBootstrapUpgradeTestSession();
        let version = unsafe { astersql_session::upgrade_def::currentBootstrapVersion } - 1;
        MustExec(
            &session,
            &format!(
                "UPDATE mysql.tidb SET variable_value='{version}' WHERE variable_name='tidb_server_version'"
            ),
            &[],
        );
        MustExec(
            &session,
            "DELETE FROM mysql.global_variables WHERE variable_name='tidb_enable_metadata_lock'",
            &[],
        );
        if let Some(value) = state {
            MustExec(
                &session,
                &format!(
                    "INSERT INTO mysql.global_variables (variable_name,variable_value) VALUES ('tidb_enable_metadata_lock','{}')",
                    u8::from(value)
                ),
                &[],
            );
        }
        let key = astersql_meta::transaction_meta_string_key(b"metadataLock");
        let ctx = kv::Context::default();
        domain.storage_handle().with_storage(|store| {
            let mut txn = store.Begin(&[]).unwrap();
            txn.Set(
                astersql_meta::transaction_meta_string_key(b"BootstrapKey"),
                version.to_string().into_bytes(),
            )
            .unwrap();
            match state {
                Some(enabled) => txn.Set(key.clone(), if enabled { b"1" } else { b"0" }.to_vec()),
                None => txn.Delete(key.clone()),
            }
            .unwrap();
            txn.Commit(&ctx).unwrap();
        });
        drop(session);
        SetEnableMDL(state != Some(true));
        let (upgraded, _normal) = BootstrapCanonicalDomainWithDDL(domain.clone(), start).unwrap();
        check("Upgrade", state == Some(true));
        check("Normal", state != Some(false));
        let expected = if state == Some(false) { "0" } else { "1" };
        domain.storage_handle().with_storage(|store| {
            let mut txn = store.Begin(&[]).unwrap();
            assert_eq!(txn.Get(&ctx, key, &[]).unwrap().Value, expected.as_bytes());
            txn.Rollback().unwrap();
        });
        let mut rows = MustExecToRecodeSet(
            &upgraded,
            "SELECT variable_value FROM mysql.global_variables WHERE variable_name='tidb_enable_metadata_lock'",
            &[],
        );
        assert_eq!(rows.Next().unwrap().unwrap()[0], expected);
        assert!(rows.Next().unwrap().is_none());
        rows.Close().unwrap();
        // Also exercise the persistent owner and its first real queue load.
        SetEnableMDL(state == Some(false));
        astersql_session::runtime::EnableMockDDLForTest(&domain).unwrap();
        check("Normal", state != Some(false));
        domain.close();
    }
}
