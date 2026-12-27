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

// EngineManager 生命周期与外部引擎查询单元测试。
//
// 覆盖 open/close/reset/cleanup、未知外部引擎统计为 None，以及
// cleanupAllLocalEngines 清空本地 file size 视图。

#![allow(dead_code)]
#![allow(non_snake_case)]

use std::sync::Arc;

use crate::engine_mgr::{StoreHelper, newEngineManager, openDuplicateDB, openPebbleDB};
use crate::local::BackendConfig;
use crate::{CancellationToken, EngineId, Result};

/// 测试用 StoreHelper：固定返回 (42, 7) TSO 与 api-v2 codec。
struct TestStoreHelper;

impl StoreHelper for TestStoreHelper {
    fn GetTS(&self, token: &CancellationToken) -> Result<(i64, i64)> {
        token.check()?;
        Ok((42, 7))
    }

    fn GetTiKVCodec(&self) -> String {
        "api-v2".to_owned()
    }
}

/// Like Go's t.TempDir, reclaim fixture storage even when a test panics.
struct BackendDirectory(std::path::PathBuf);

impl Drop for BackendDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Atomically reserve a directory, including across test processes and PID reuse.
fn getBackendConfig() -> (BackendConfig, BackendDirectory) {
    let directory = loop {
        let path = std::env::temp_dir().join(format!(
            "astersql-ingestctrl-{}-{}",
            std::process::id(),
            EngineId::new()
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => break BackendDirectory(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!(
                "cannot create backend directory {}: {error}",
                path.display()
            ),
        }
    };
    let mut config = BackendConfig::default();
    config.local_store_dir = directory.0.to_string_lossy().into_owned();
    config.worker_concurrency = 8;
    (config, directory)
}

// TestEngineManager 对应 Go 的同名测试：覆盖 open、close、reset、cleanup 和本地目录清空。
/// 覆盖 open 分配 TSO、close、未知 ID 失败、reset、cleanup 与 codec 透传。
#[test]
pub fn TestEngineManager() {
    let (config, _directory) = getBackendConfig();
    let path = config.local_store_dir.clone();
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct SingleAllocation(AtomicUsize);
    impl StoreHelper for SingleAllocation {
        fn GetTS(&self, token: &CancellationToken) -> Result<(i64, i64)> {
            token.check()?;
            assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0);
            Ok((1, 0))
        }

        fn GetTiKVCodec(&self) -> String {
            "api-v2".into()
        }
    }

    let helper = Arc::new(SingleAllocation::default());
    let backend = crate::local::NewBackend(config.clone(), helper.clone(), None, None).unwrap();
    let manager = &backend.engine_manager;
    let token = CancellationToken::default();
    let engine_id = EngineId::new();
    let engine = manager.openEngine(&token, engine_id, 96, 32).unwrap();
    let old_ts = engine.engine_meta.ts.load(Ordering::Acquire);
    assert_eq!(old_ts, 1 << 18);
    engine.engine_meta.total_size.store(1, Ordering::Release);
    assert_eq!(1, manager.engineFileSizes().len());
    let old_db = engine.db_identity();
    assert_eq!(0, manager.getImportedKVCount(engine_id));
    assert!(manager.closeEngine(EngineId::new(), false).is_err());

    let next_ts = old_ts + 1;
    manager.resetEngine(&token, EngineId::new(), next_ts).unwrap();
    manager.resetEngine(&token, engine_id, next_ts).unwrap();
    assert_eq!(engine.engine_meta.ts.load(Ordering::Acquire), next_ts);
    assert_eq!(engine.KVStatistics(), (0, 0));
    assert_ne!(old_db, engine.db_identity());
    let meta = _directory.0.join(engine_id.to_string()).join("reset-ts");
    assert_eq!(std::fs::read(&meta).unwrap(), next_ts.to_be_bytes());

    manager.flushEngine(engine_id).unwrap();
    manager.closeEngine(engine_id, false).unwrap();
    drop(backend);
    let backend = crate::local::NewBackend(config, helper.clone(), None, None).unwrap();
    let manager = &backend.engine_manager;
    let engine = backend.OpenEngine(&token, engine_id).unwrap();
    assert_eq!(engine.engine_meta.ts.load(Ordering::Acquire), next_ts);
    assert_eq!(engine.KVStatistics(), (0, 0));
    assert_eq!(manager.engineFileSizes().len(), 1);

    backend.ResetEngineSkipAllocTS(&token, engine_id).unwrap();
    assert_eq!(engine.engine_meta.ts.load(Ordering::Acquire), 0);
    assert!(!meta.exists());
    backend.SetTSBeforeImportEngine(engine_id, next_ts + 1).unwrap();
    assert_eq!(engine.engine_meta.ts.load(Ordering::Acquire), next_ts + 1);
    assert_eq!(helper.0.load(Ordering::SeqCst), 1);
    manager.cleanupEngine(EngineId::new()).unwrap();
    manager.cleanupEngine(engine_id).unwrap();
    assert!(manager.engineFileSizes().is_empty());
    assert_eq!("api-v2", manager.GetTiKVCodec());
    manager.close();
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn TestOpenDuplicateDBCleansUpAfterFailure() {
    let (_, directory) = getBackendConfig();
    let store_dir = directory.0.join("not-a-directory");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    std::io::Write::write_all(&mut options.open(&store_dir).unwrap(), b"x").unwrap();

    assert!(matches!(openDuplicateDB(&store_dir), Err(crate::Error::Io(_))));
    assert_eq!(std::fs::read(&store_dir).unwrap(), b"x");

    // A failed open must drop resources captured by the pending DB constructor.
    let resource = Arc::new(());
    let weak = Arc::downgrade(&resource);
    let result = openPebbleDB(&store_dir.join("duplicates"), move || resource);
    assert!(result.is_err());
    assert!(weak.upgrade().is_none());

    std::fs::remove_file(&store_dir).unwrap();
    let db = openDuplicateDB(&store_dir).unwrap();
    assert!(db.lock().unwrap().is_empty());
    assert!(store_dir.join("duplicates").is_dir());
}

#[test]
fn duplicate_db_open_failure_prevents_manager_creation_only_when_enabled() {
    let (mut config, directory) = getBackendConfig();
    let path = directory.0.join("duplicates");
    std::fs::write(&path, b"x").unwrap();
    let new_manager = |config| {
        newEngineManager(
            config,
            Arc::new(TestStoreHelper),
            crate::local::membuf::NewPool(vec![]),
        )
    };
    config.duplicate_detection = true;
    assert!(matches!(new_manager(config.clone()), Err(crate::Error::Io(_))));
    config.duplicate_detection = false;
    let manager = new_manager(config).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"x");
    manager.close();
}

#[test]
fn failed_engine_open_leaves_registry_empty_for_retry() {
    let (config, directory) = getBackendConfig();
    let manager = newEngineManager(
        config,
        Arc::new(TestStoreHelper),
        crate::local::membuf::NewPool(vec![]),
    )
    .unwrap();
    let token = CancellationToken::default();
    let id = EngineId::new();
    let path = directory.0.join(id.to_string());
    std::fs::write(&path, b"x").unwrap();
    assert!(matches!(
        manager.openEngine(&token, id, 96, 32),
        Err(crate::Error::Io(_))
    ));
    assert!(manager.engineFileSizes().is_empty());
    std::fs::remove_file(&path).unwrap();
    manager.openEngine(&token, id, 96, 32).unwrap();
    assert!(path.is_dir());
    manager.close();
}

/// 与 Go 的 LoadOrStore/open 语义一致：重复打开同一 ID 不新增引擎也不报错。
#[test]
pub fn open_engine_is_idempotent_for_an_existing_id() {
    let (config, _directory) = getBackendConfig();
    let path = config.local_store_dir.clone();
    let manager = newEngineManager(
        config,
        Arc::new(TestStoreHelper),
        crate::local::membuf::NewPool(vec![]),
    )
    .unwrap();
    let token = CancellationToken::default();
    let engine_id = EngineId::new();

    let first = manager.openEngine(&token, engine_id, 96, 32).unwrap();
    let second = manager.openEngine(&token, engine_id, 96, 32).unwrap();

    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(1, manager.engineFileSizes().len());
    manager.close();
    assert!(!std::path::Path::new(&path).exists());
}

/// Go 的 resetEngine 对未知本地/外部引擎记录告警后返回成功。
#[test]
pub fn reset_missing_engine_is_a_noop() {
    let (config, _directory) = getBackendConfig();
    let path = config.local_store_dir.clone();
    let manager = newEngineManager(
        config,
        Arc::new(TestStoreHelper),
        crate::local::membuf::NewPool(vec![]),
    )
    .unwrap();

    manager
        .resetEngine(&CancellationToken::default(), EngineId::new(), 0)
        .unwrap();

    manager.close();
    assert!(!std::path::Path::new(&path).exists());
}

// TestCleanupAllLocalEnginesLogsErrorOnly 对应 Go 测试：cleanupAllLocalEngines 记录错误但清空 file size 视图。
/// 打开多个引擎后 cleanupAllLocalEngines 应清空 engineFileSizes。
#[test]
pub fn TestCleanupAllLocalEnginesLogsErrorOnly() {
    let (config, _directory) = getBackendConfig();
    let path = config.local_store_dir.clone();
    let manager = newEngineManager(
        config,
        Arc::new(TestStoreHelper),
        crate::local::membuf::NewPool(vec![]),
    )
    .unwrap();
    let token = CancellationToken::default();
    manager.openEngine(&token, EngineId::new(), 64, 16).unwrap();
    manager.openEngine(&token, EngineId::new(), 64, 16).unwrap();
    manager.cleanupAllLocalEngines();
    assert!(manager.engineFileSizes().is_empty());
    manager.close();
    assert!(!std::path::Path::new(&path).exists());
}

/// Independent test processes must not share or remove each other's backend directory.
#[test]
fn cross_process_engine_directories_are_isolated() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};

    const CHILD_ENV: &str = "ASTERSQL_ENGINE_DIRECTORY_CHILD";
    const PATH_PREFIX: &str = "ENGINE_DIRECTORY=";
    if std::env::var_os(CHILD_ENV).is_some() {
        let (config, _directory) = getBackendConfig();
        let path = config.local_store_dir.clone();
        let manager = newEngineManager(
            config,
            Arc::new(TestStoreHelper),
            crate::local::membuf::NewPool(vec![]),
        )
        .unwrap();
        manager
            .openEngine(&CancellationToken::default(), EngineId::new(), 96, 32)
            .unwrap();
        println!("{PATH_PREFIX}{path}");
        std::io::stdout().flush().unwrap();
        let mut release = String::new();
        std::io::stdin().read_line(&mut release).unwrap();
        manager.close();
        assert!(!std::path::Path::new(&path).exists());
        return;
    }

    // Reap children even if a setup assertion fails, so no backend outlives the test.
    struct TestProcess(Child);
    impl Drop for TestProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let spawn = || {
        let mut process = TestProcess(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine_mgr_test::cross_process_engine_directories_are_isolated",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let path = BufReader::new(process.0.stdout.as_mut().unwrap())
            .lines()
            .map(|line| line.unwrap())
            .find_map(|line| {
                line.split_once(PATH_PREFIX)
                    .map(|(_, path)| path.to_owned())
            })
            .expect("child must report its open backend directory");
        (process, path)
    };
    let (mut first, first_path) = spawn();
    let (mut second, second_path) = spawn();
    first.0.stdin.take().unwrap().write_all(b"\n").unwrap();
    let first_status = first.0.wait().unwrap();
    let second_survived = std::path::Path::new(&second_path).is_dir();
    second.0.stdin.take().unwrap().write_all(b"\n").unwrap();
    let second_status = second.0.wait().unwrap();

    assert!(first_status.success());
    assert!(second_status.success());
    assert_ne!(
        first_path, second_path,
        "processes must own distinct directories"
    );
    assert!(
        second_survived,
        "closing one manager removed the other's directory"
    );
    assert!(!std::path::Path::new(&first_path).exists());
    assert!(!std::path::Path::new(&second_path).exists());
}
