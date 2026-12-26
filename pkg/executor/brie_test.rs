// Copyright 2026 AsterSQL.
// Copyright 2021 PingCAP, Inc.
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

// BRIE（Backup/Restore/Import/Export）基础类型的单元测试。
//
// 校验 `brieKind` 的 SQL 表面字符串、`BrieError` 显示，以及
// `resultChunk` 的推行与 reset 行为。

use astersql_table_tables::tables::{SequenceAllocator, SequenceCommon, TableError};
use astersql_util_sqlexec::{GetExecOption, OptionFuncAlias};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::brie::{
    BRIEExec, BrieError, BrieErrorKind, BrieResult, ResetGlobalBRIEQueueForTest,
    alterTableModeArgs, backupConfig, backupMetadata, brieErrorClass, brieKind, brieOption,
    brieOptionType, brieRuntime, brieStmt, brieTaskInfo, cipherInfo, commonConfig,
    createTableOption, current_queue, databaseInfo, datum, executorBuilder, globalConfig,
    mapBRIEError, normalizedStorage, now_millis, outdatedDuration, placementPolicyInfo,
    refreshMetaArgs, restoreConfig, resultChunk, showConfig, sqlTime, tableFilter, tableInfo,
    taskContext, tidbGlue,
};

#[derive(Default)]
pub(crate) struct MockRuntime {
    pub(crate) restore: Mutex<RestoreState>,
    warnings: Mutex<Vec<u64>>,
    kill_error: Mutex<Option<BrieError>>,
}

pub(crate) fn new_brie_glue_for_test(runtime: Arc<MockRuntime>) -> tidbGlue {
    tidbGlue {
        sessionID: runtime.connection_id(),
        runtime,
        progress: Arc::new(crate::brie::brieTaskProgress::waiting()),
        info: Arc::new(Mutex::new(brieTaskInfo::new(brieKind::Restore))),
    }
}

// One cache per round for the test sequences (1..=1000, increment 1).
#[derive(Default)]
struct SequenceStore {
    base: i64,
    round: i64,
    cycle: bool,
}

impl SequenceAllocator for SequenceStore {
    fn alloc_cache(&mut self) -> Result<(i64, i64, i64), TableError> {
        if self.base == 1000 {
            if !self.cycle {
                return Err(TableError::SequenceRunOut);
            }
            self.base = 0;
            self.round += 1;
        }
        let base = self.base;
        self.base = 1000;
        Ok((base, self.base, self.round))
    }

    fn rebase(&mut self, value: i64) -> Result<(i64, bool), TableError> {
        self.base = value;
        Ok((value, false))
    }
}

#[derive(Default)]
pub(crate) struct RestoreState {
    pub(crate) global_autocommit: bool,
    pub(crate) autocommit: Option<bool>,
    pub(crate) in_txn: bool,
    pub(crate) fail_setup: bool,
    pub(crate) closed: Vec<u64>,
    pub(crate) bypass: Option<(u64, String)>,
    pub(crate) databases: BTreeMap<String, bool>,
    sequences: BTreeMap<String, SequenceCommon>,
    pub(crate) batches: usize,
}

impl RestoreState {
    fn create(&mut self, db: &str, table: &tableInfo) -> BrieResult {
        if self.in_txn {
            return Err(BrieError::new("previous SQL transaction still open"));
        }
        assert!(self.databases.contains_key(db));
        let meta = table.sequence.clone().unwrap();
        let store = SequenceStore {
            cycle: meta.cycle,
            ..Default::default()
        };
        let key = format!("{db}.{}", table.name);
        self.sequences
            .insert(key, SequenceCommon::new(meta, Box::new(store)));
        Ok(())
    }

    pub(crate) fn sequence_sql(&mut self, id: u64, sql: &str) -> BrieResult<i64> {
        let (op, args) = sql.strip_suffix(')').unwrap().split_once('(').unwrap();
        let (key, value) = args.split_once(", ").unwrap_or((args, ""));
        let (db, _) = key.split_once('.').unwrap();
        if self.databases[db]
            && !self
                .bypass
                .as_ref()
                .is_some_and(|(owner, name)| *owner == id && name == db)
        {
            return Err(BrieError::new(format!(
                "Schema '{db}' is in read only mode."
            )));
        }
        let sequence = self.sequences.get_mut(key).unwrap();
        match op {
            "do nextval" | "select nextval" => sequence.next_value(),
            "do setval" | "select setval" => {
                sequence.set_value(value.parse().unwrap()).map(|v| v.0)
            }
            _ => panic!("unexpected SQL {sql}"),
        }
        .map_err(|err| BrieError::new(format!("{err:?}")))
    }
}

impl brieRuntime for MockRuntime {
    fn global_config(&self) -> globalConfig {
        globalConfig {
            pdAddresses: vec!["pd-1:2379".into(), "pd-2:2379".into()],
            tls: Default::default(),
            storeType: "tikv".into(),
        }
    }
    fn sem_v1_enabled(&self) -> bool {
        false
    }
    fn normalize_storage_url(
        &self,
        raw: &str,
        _: &mut commonConfig,
    ) -> BrieResult<normalizedStorage> {
        Ok(normalizedStorage {
            url: raw.into(),
            scheme: raw.split(':').next().unwrap_or_default().into(),
        })
    }
    fn restore_brie_query(&self, stmt: &brieStmt) -> BrieResult<String> {
        let direction = if stmt.kind == brieKind::Restore {
            "FROM"
        } else {
            "TO"
        };
        Ok(format!(
            "{} DATABASE * {direction} '{}'",
            stmt.kind, stmt.storage
        ))
    }
    fn read_cipher_key_file(&self, _: &str) -> BrieResult<Vec<u8>> {
        Ok(vec![b'A'; 128])
    }
    fn parse_timestamp(&self, value: &str, _: &str) -> BrieResult<u64> {
        value.parse().map_err(|e| BrieError::new(format!("{e}")))
    }
    fn connection_id(&self) -> u64 {
        7
    }
    fn timezone(&self) -> String {
        "UTC".into()
    }
    fn check_killed(&self) -> BrieResult {
        match self.kill_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn append_job_not_found_warning(&self, id: u64) {
        self.warnings.lock().unwrap().push(id);
    }
    fn read_backup_metadata(&self, _: &taskContext, _: &showConfig) -> BrieResult<backupMetadata> {
        Ok(Default::default())
    }
    fn format_tso_time(&self, tso: u64, _: &str) -> BrieResult<sqlTime> {
        Ok(sqlTime {
            unixMillis: tso as i64,
            valid: true,
        })
    }
    fn run_backup(&self, _: &taskContext, _: &mut tidbGlue, _: &backupConfig) -> BrieResult {
        Ok(())
    }
    fn run_restore(&self, _: &taskContext, _: &mut tidbGlue, _: &restoreConfig) -> BrieResult {
        Ok(())
    }
    fn domain_handle(&self, _: u64) -> BrieResult<u64> {
        Ok(1)
    }
    fn storage_handle(&self, _: u64) -> BrieResult<u64> {
        Ok(2)
    }
    fn create_session(&self, parent: u64) -> BrieResult<u64> {
        assert_eq!(parent, self.connection_id());
        Ok(3)
    }
    fn set_session_system_var(&self, id: u64, name: &str, value: &str) -> BrieResult {
        assert_eq!((id, name, value), (3, "autocommit", "1"));
        let mut state = self.restore.lock().unwrap();
        if state.fail_setup {
            return Err(BrieError::new("autocommit setup failed"));
        }
        state.autocommit = Some(value == "1");
        Ok(())
    }
    fn close_session(&self, id: u64) {
        self.restore.lock().unwrap().closed.push(id);
    }
    fn tidb_info(&self) -> String {
        "Release Version: test\nGit Commit Hash: test\nGoVersion: test".into()
    }
    fn execute_restricted_brie_sql(
        &self,
        id: u64,
        opts: Vec<OptionFuncAlias>,
        sql: &str,
    ) -> BrieResult {
        assert!(GetExecOption(opts).UseCurSession);
        assert_eq!(id, 3);
        let mut state = self.restore.lock().unwrap();
        if sql == "set @@sql_mode = ''" {
            let global = state.global_autocommit;
            state.autocommit.get_or_insert(global);
            return Ok(());
        }
        state.in_txn = state.autocommit != Some(true);
        state.sequence_sql(id, sql).map(|_| ())
    }
    fn execute_internal_brie_sql(&self, _: u64, _: &str, _: &[datum]) -> BrieResult {
        Ok(())
    }
    fn create_database(&self, id: u64, schema: &databaseInfo) -> BrieResult {
        assert_eq!(id, 3);
        self.restore
            .lock()
            .unwrap()
            .databases
            .insert(schema.name.clone(), schema.read_only);
        Ok(())
    }
    fn create_table(
        &self,
        id: u64,
        db: &str,
        table: &tableInfo,
        _: &[createTableOption],
    ) -> BrieResult {
        assert_eq!(id, 3);
        self.restore.lock().unwrap().create(db, table)
    }
    fn create_tables(
        &self,
        id: u64,
        tables: &BTreeMap<String, Vec<tableInfo>>,
        _: &[createTableOption],
    ) -> BrieResult {
        assert_eq!(id, 3);
        let mut state = self.restore.lock().unwrap();
        state.batches += 1;
        for (db, group) in tables {
            for table in group {
                state.create(db, table)?;
            }
        }
        Ok(())
    }
    fn query_string(&self, _: u64) -> String {
        String::new()
    }
    fn set_query_string(&self, _: u64, _: &str) {}
    fn create_placement_policy_ignore_existing(
        &self,
        _: u64,
        _: &placementPolicyInfo,
    ) -> BrieResult {
        Ok(())
    }
    fn global_table_value(&self, _: u64, _: &str) -> BrieResult<String> {
        Ok(String::new())
    }
    fn global_system_variable(&self, _: u64, _: &str) -> BrieResult<String> {
        Ok(String::new())
    }
    fn alter_table_mode(&self, _: u64, _: &alterTableModeArgs) -> BrieResult {
        Ok(())
    }
    fn refresh_meta(&self, _: u64, _: &refreshMetaArgs) -> BrieResult {
        Ok(())
    }
    fn log_one_shot_session_closed(&self) {}
}

fn option(optionType: brieOptionType, uintValue: u64, stringValue: &str) -> brieOption {
    brieOption {
        optionType,
        uintValue,
        stringValue: stringValue.into(),
    }
}

fn statement(kind: brieKind, options: Vec<brieOption>) -> brieStmt {
    brieStmt {
        kind,
        storage: "noop://bucket/prefix".into(),
        jobID: 0,
        options,
        tables: vec![tableFilter {
            schema: "db".into(),
            table: "t".into(),
        }],
        schemas: Vec::new(),
    }
}

#[test]
/// kind 显示名、错误文本与 resultChunk 行缓冲行为。
fn brie_kinds_and_result_chunk_match_sql_surface() {
    assert_eq!(brieKind::Backup.to_string(), "BACKUP");
    assert_eq!(brieKind::Restore.to_string(), "RESTORE");
    assert_eq!(brieKind::ShowBackupMeta.to_string(), "SHOW BACKUP META");
    assert_eq!(BrieError::new("backup failed").to_string(), "backup failed");
    let mut chunk = resultChunk::default();
    chunk.push_row(vec![datum::String("db".into()), datum::Unsigned(42)]);
    assert_eq!(
        chunk.rows,
        vec![vec![datum::String("db".into()), datum::Unsigned(42)]]
    );
    chunk.reset();
    assert!(chunk.rows.is_empty());
}

#[test]
fn map_brie_error_preserves_kill_and_cancel_causes() {
    let runtime = MockRuntime::default();
    let ordinary = mapBRIEError(
        &runtime,
        Err(BrieError::new("disk full")),
        Some(brieErrorClass::Backup),
    )
    .unwrap_err();
    assert_eq!(BrieErrorKind::BackupFailed, ordinary.kind());

    *runtime.kill_error.lock().unwrap() = Some(BrieError::query_interrupted(
        "outer wrapper: query interrupted",
    ));
    let killed = mapBRIEError(
        &runtime,
        Err(BrieError::new("context canceled")),
        Some(brieErrorClass::Backup),
    )
    .unwrap_err();
    assert_eq!(BrieErrorKind::QueryInterrupted, killed.kind());

    *runtime.kill_error.lock().unwrap() = None;
    let canceled = mapBRIEError(
        &runtime,
        Err(BrieError::new("context canceled")),
        Some(brieErrorClass::Restore),
    )
    .unwrap_err();
    assert_eq!(BrieErrorKind::RestoreFailed, canceled.kind());
}

#[test]
fn queued_brie_cancellation_records_terminal_state() {
    ResetGlobalBRIEQueueForTest();
    let runtime: Arc<dyn brieRuntime> = Arc::new(MockRuntime::default());
    let info = Arc::new(Mutex::new(brieTaskInfo::new(brieKind::Backup)));
    let mut executor = BRIEExec {
        backupCfg: Some(backupConfig::default()),
        restoreCfg: None,
        showConfig: None,
        info: Some(info.clone()),
        runtime,
        sessionID: 1,
    };
    let context = taskContext::default();
    context.cancel();
    let error = executor
        .Next(&context, &mut resultChunk::default())
        .unwrap_err();
    assert_eq!(BrieErrorKind::ContextCanceled, error.kind());
    let info = info.lock().unwrap();
    assert!(info.finishTime.valid);
    assert_eq!(error.to_string(), info.message);
}

#[test]
fn clear_task_keeps_unfinished_brie_tasks() {
    ResetGlobalBRIEQueueForTest();
    let queue = current_queue();
    let running = Arc::new(Mutex::new(brieTaskInfo::new(brieKind::Backup)));
    let (_, running_id) = queue.registerTask(taskContext::default(), running);
    let finished = Arc::new(Mutex::new(brieTaskInfo::new(brieKind::Backup)));
    let (_, finished_id) = queue.registerTask(taskContext::default(), finished.clone());
    finished.lock().unwrap().finishTime = sqlTime {
        unixMillis: now_millis() - outdatedDuration.as_millis() as i64 - 1,
        valid: true,
    };
    queue.clearTask();

    assert!(queue.queryTask(running_id).is_some());
    assert!(queue.queryTask(finished_id).is_none());
}

#[test]
fn brie_builder_options_match_go_backup_and_restore_config() {
    let runtime: Arc<dyn brieRuntime> = Arc::new(MockRuntime::default());
    let mut builder = executorBuilder {
        runtime: runtime.clone(),
        sessionID: 11,
        error: None,
    };
    let mut backup = statement(
        brieKind::Backup,
        vec![
            option(brieOptionType::ChecksumConcurrency, 4, ""),
            option(brieOptionType::IgnoreStats, 1, ""),
            option(brieOptionType::CompressionLevel, 4, ""),
            option(brieOptionType::Compression, 0, "lz4"),
            option(brieOptionType::EncryptionMethod, 0, "aes256-ctr"),
            option(brieOptionType::EncryptionKeyFile, 0, "/tmp/keyfile"),
            option(brieOptionType::LastBackupTSO, 101, ""),
            option(brieOptionType::BackupTSO, 202, ""),
        ],
    );
    let executor = builder
        .buildBRIE(&mut backup)
        .expect("backup config must build");
    let crate::brie::brieExecutor::Main(executor) = executor else {
        panic!("expected main executor")
    };
    let config = executor.backupCfg.expect("backup config");
    assert_eq!(config.common.pdAddresses, ["pd-1:2379", "pd-2:2379"]);
    assert_eq!(config.common.storage, "noop://bucket/prefix");
    assert_eq!(config.common.checksumConcurrency, 4);
    assert!(!config.common.checksum);
    assert_eq!(
        config.common.cipher,
        cipherInfo {
            method: "aes256-ctr".into(),
            key: vec![b'A'; 128]
        }
    );
    assert_eq!(config.common.filterStrings, ["`db`.`t`"]);
    assert!(config.common.caseInsensitiveFilter);
    assert_eq!(config.compression, "lz4");
    assert_eq!(config.compressionLevel, 4);
    assert!(config.ignoreStats);
    assert_eq!(config.lastBackupTS, 101);
    assert_eq!(config.backupTS, 202);
    assert_eq!(backup.storage, "noop://bucket/prefix");

    let mut restore = statement(
        brieKind::Restore,
        vec![
            option(brieOptionType::ChecksumConcurrency, 4, ""),
            option(brieOptionType::WaitTiFlashReady, 1, ""),
            option(brieOptionType::WithSystemTable, 1, ""),
            option(brieOptionType::LoadStats, 1, ""),
            option(brieOptionType::Online, 1, ""),
        ],
    );
    let executor = builder
        .buildBRIE(&mut restore)
        .expect("restore config must build");
    let crate::brie::brieExecutor::Main(executor) = executor else {
        panic!("expected main executor")
    };
    let config = executor.restoreCfg.expect("restore config");
    assert_eq!(config.common.checksumConcurrency, 4);
    assert!(!config.common.checksum);
    assert!(config.waitTiFlashReady);
    assert!(config.withSystemTable);
    assert!(config.loadStats);
    assert!(config.online);
}

#[test]
fn brie_builder_rejects_invalid_go_options() {
    let runtime: Arc<dyn brieRuntime> = Arc::new(MockRuntime::default());
    for (kind, option, expected) in [
        (
            brieKind::Backup,
            option(brieOptionType::EncryptionMethod, 0, "rot13"),
            "unsupported encryption method: rot13",
        ),
        (
            brieKind::Backup,
            option(brieOptionType::Compression, 0, "gzip"),
            "unsupported compression type: gzip",
        ),
    ] {
        let mut builder = executorBuilder {
            runtime: runtime.clone(),
            sessionID: 1,
            error: None,
        };
        let mut statement = statement(kind, vec![option]);
        assert!(builder.buildBRIE(&mut statement).is_none());
        assert_eq!(builder.error.expect("builder error").to_string(), expected);
    }
}

#[test]
fn port_cb395494e6_brie_rejects_malformed_query_without_secret_leak() {
    let runtime: Arc<dyn brieRuntime> = Arc::new(MockRuntime::default());
    for scheme in ["s3", "gcs", "gs"] {
        let mut builder = executorBuilder {
            runtime: runtime.clone(),
            sessionID: 1,
            error: None,
        };
        let mut stmt = statement(brieKind::Backup, vec![]);
        stmt.storage = format!("{scheme}://bucket/a?sse-kms-context=%zz-secret-value");
        assert!(builder.buildBRIE(&mut stmt).is_none());
        let error = builder.error.unwrap().to_string();
        assert!(error.contains("invalid destination URL"));
        assert!(!error.contains("secret-value"));
    }
}

#[test]
#[allow(non_snake_case)]
fn TestBRIEBuilderOptions() {
    for scheme in ["s3", "ks3", "oss"] {
        for kind in [brieKind::Backup, brieKind::Restore] {
            let mut builder = executorBuilder {
                runtime: Arc::new(MockRuntime::default()),
                sessionID: 1,
                error: None,
            };
            let storage = format!("{scheme}://bucket/prefix");
            let mut stmt = statement(kind, vec![]);
            stmt.tables.clear();
            stmt.storage =
                format!("{storage}?access-key=FAKE_AK&secret-access-key=FAKE_SK&region=us-east-1");
            let Some(crate::brie::brieExecutor::Main(exec)) = builder.buildBRIE(&mut stmt) else {
                panic!("failed to build {kind} for {scheme}: {:?}", builder.error);
            };
            assert!(builder.error.is_none());
            let info = exec.info.unwrap();
            let info = info.lock().unwrap();
            assert_eq!(info.storage, storage);
            assert!(info.query.contains(&storage));
            assert!(!info.query.contains("FAKE_AK"));
            assert!(!info.query.contains("FAKE_SK"));
            let common = match kind {
                brieKind::Backup => exec.backupCfg.unwrap().common,
                brieKind::Restore => exec.restoreCfg.unwrap().common,
                _ => unreachable!(),
            };
            let s3 = common.backendOptions.s3;
            assert_eq!(s3.access_key, "FAKE_AK");
            assert_eq!(s3.secret_access_key, "FAKE_SK");
            assert_eq!(s3.region, "us-east-1");
        }
    }
}

#[test]
fn TestBRIEBuilderOptionsTOS() {
    let mut builder = executorBuilder {
        runtime: Arc::new(MockRuntime::default()),
        sessionID: 1,
        error: None,
    };
    let mut stmt = statement(brieKind::Backup, vec![]);
    stmt.storage="tos://bucket/prefix?region=cn-beijing&access-key=ak-1&secret-access-key=private-secret&session-token=private-token".into();
    let crate::brie::brieExecutor::Main(exec) = builder.buildBRIE(&mut stmt).unwrap() else {
        panic!()
    };
    let cfg = exec.backupCfg.unwrap().common;
    let s3 = cfg.backendOptions.s3;
    assert_eq!(cfg.storage, "tos://bucket/prefix");
    assert_eq!(s3.region, "cn-beijing");
    assert_eq!(s3.access_key, "ak-1");
    assert_eq!(s3.secret_access_key, "private-secret");
    assert_eq!(s3.session_token, "private-token");
    let info = exec.info.unwrap();
    let info = info.lock().unwrap();
    assert_eq!(info.storage, cfg.storage);
    assert!(!info.query.contains("private-"));
}
