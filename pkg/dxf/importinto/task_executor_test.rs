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

// Import Into 任务执行器的可执行 Go 对照回归。

#[test]
fn zero_writer_budget_keeps_go_default_block_size() {
    assert_eq!(
        crate::task_executor::getAdjustedBlockSize(0, 16 * 1024 * 1024),
        16 * 1024 * 1024
    );
}

#[test]
fn duplicate_key_error_is_normalized_to_go_executor_code() {
    let duplicate = astersql_lightning_common::ErrFoundDuplicateKeys(&[0x80, 0x81], &[0x01]);
    let error = crate::task_executor::normalizeSubtaskErr(anyhow::Error::new(duplicate));
    assert!(error.to_string().contains("[executor:8167]"));
    assert!(!error.to_string().contains("found duplicate key"));
    let wrapped = astersql_lightning_common::CommonError::new("wrapped", "outer").wrap(
        astersql_lightning_common::CommonError::new("wrapped", "middle").wrap(
            astersql_lightning_common::ErrFoundDuplicateKeys(&[0x80], &[0x01]),
        ),
    );
    let wrapped = crate::task_executor::normalizeSubtaskErr(anyhow::Error::new(wrapped));
    assert!(wrapped.to_string().contains("[executor:8167]"));
    let go_error = astersql_errors::Normalize(
        "found duplicate key '%s', value '%s'",
        &[astersql_errors::RFCCodeText(
            "Lightning:Restore:ErrFoundDuplicateKey",
        )],
    )
    .FastGenByArgs(&["\\x80\\x81".into(), "\\x01".into()]);
    let traced = astersql_errors::Trace(Some(go_error)).unwrap();
    let normalized = crate::task_executor::normalizeSubtaskErr(anyhow::Error::new(traced));
    assert!(normalized.to_string().contains("[executor:8167]"));
    let sort_duplicate = astersql_ingestor_globalsort::Error::DuplicateKey {
        key: vec![0x80],
        value: vec![0x01],
    };
    let normalized = crate::task_executor::normalizeSubtaskErr(anyhow::Error::new(sort_duplicate));
    assert!(normalized.to_string().contains("[executor:8167]"));
    let other = crate::task_executor::normalizeSubtaskErr(anyhow::anyhow!("other error"));
    assert_eq!(other.to_string(), "other error");
}

#[test]
fn import_step_dispatch_uses_bound_runtime_store_for_all_host_stages() {
    use astersql_dxf_framework_proto::{step, subtask::StepResource};
    use astersql_dxf_framework_taskexecutor_execute as execute;
    use std::sync::{Arc, Mutex};

    struct Step;
    impl execute::StepExecFrameworkInfo for Step {
        fn restricted(&self) {}
        fn GetStep(&self) -> step::Step {
            0
        }
        fn GetResource(&self) -> Option<Arc<StepResource>> {
            None
        }
        fn SetResource(&self, _: Arc<StepResource>) {}
        fn GetMeterRecorder(&self) -> Option<Arc<astersql_dxf_framework_metering::Recorder>> {
            None
        }
        fn GetCheckpointUpdateFunc(&self) -> Option<execute::CheckpointUpdateFunc> {
            None
        }
        fn GetCheckpointFunc(&self) -> Option<execute::CheckpointGetFunc> {
            None
        }
    }
    impl execute::StepExecutor for Step {
        fn Init(&mut self, _: execute::Context) -> anyhow::Result<()> {
            Ok(())
        }
        fn RunSubtask(
            &mut self,
            _: execute::Context,
            _: &mut astersql_dxf_framework_proto::subtask::Subtask,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn RealtimeSummary(&mut self) -> Option<&execute::SubtaskSummary> {
            None
        }
        fn ResetSummary(&mut self) {}
        fn Cleanup(&mut self, _: execute::Context) -> anyhow::Result<()> {
            Ok(())
        }
        fn TaskMetaModified(&mut self, _: execute::Context, _: Vec<u8>) -> anyhow::Result<()> {
            Ok(())
        }
        fn ResourceModified(
            &mut self,
            _: execute::Context,
            _: &StepResource,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn SetFrameworkInfo(&mut self, _: execute::FrameworkInfo) {}
    }
    struct Host {
        store: Arc<astersql_store_mockstore_mockstorage::MockStorage>,
        calls: Mutex<Vec<step::Step>>,
    }
    struct Backend;
    impl crate::task_executor::WriteIngestBackend for Backend {
        fn SetCollector(&self, _: Arc<dyn execute::Collector + Send + Sync>) {}
        fn CurrentVersion(&self) -> anyhow::Result<u64> {
            Ok(99)
        }
        fn NewExternalEngine(
            &self,
            _: &crate::task_executor::WriteIngestRequest,
            _: usize,
        ) -> anyhow::Result<Box<dyn crate::task_executor::WriteIngestEngine>> {
            Ok(Box::new(Port373679Engine {
                events: Default::default(),
                count: 0,
            }))
        }
        fn IngestExternalEngine(
            &self,
            _: &dyn crate::task_executor::WriteIngestEngine,
            _: i64,
            _: i64,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn Close(&self) {}
    }
    impl crate::task_executor::ImportStepHost for Host {
        fn TaskStore(&self) -> Arc<dyn astersql_kv::Storage + Send + Sync> {
            self.store.clone()
        }
        fn QueryRunner(&self) -> Option<Arc<dyn crate::task_executor::ImportQueryRunner>> {
            struct Runner;
            impl crate::task_executor::ImportQueryRunner for Runner {
                fn RunImportQuery(
                    &self,
                    _: execute::Context,
                    _: Arc<astersql_executor_importer::QuerySource>,
                    _: &str,
                    _: usize,
                    _: i64,
                    _: crate::task_executor::QueryChunkSender,
                ) -> Result<(), astersql_errors::SharedError> {
                    Ok(())
                }
            }
            Some(Arc::new(Runner))
        }
        fn NewWriteIngestBackend(
            &self,
            _: &astersql_dxf_framework_proto::task::Task,
            _: &crate::TaskMeta,
            store: Arc<dyn astersql_kv::Storage + Send + Sync>,
        ) -> Result<Arc<dyn crate::task_executor::WriteIngestBackend>, astersql_errors::SharedError>
        {
            assert!(Arc::ptr_eq(
                &store,
                &(self.store.clone() as Arc<dyn astersql_kv::Storage + Send + Sync>)
            ));
            assert_eq!(store.GetKeyspace(), "task_ks");
            Ok(Arc::new(Backend))
        }
        fn NewStepExecutor(
            &self,
            stage: step::Step,
            _: &astersql_dxf_framework_proto::task::Task,
            _: &crate::TaskMeta,
            store: Arc<dyn astersql_kv::Storage + Send + Sync>,
        ) -> Result<Box<dyn execute::StepExecutor>, astersql_errors::SharedError> {
            assert!(Arc::ptr_eq(
                &store,
                &(self.store.clone() as Arc<dyn astersql_kv::Storage + Send + Sync>)
            ));
            assert_eq!(store.GetKeyspace(), "task_ks");
            self.calls.lock().unwrap().push(stage);
            Ok(Box::new(Step))
        }
    }
    let kv_store = astersql_store_mockstore_mockstorage::KVStore::New(Arc::new(
        astersql_store_mockstore_mockstorage::MemoryPdClient::default(),
    ));
    let host = Arc::new(Host {
        store: astersql_store_mockstore_mockstorage::NewMockStorage(
            kv_store,
            Some(astersql_store_mockstore_mockstorage::KeyspaceMeta {
                Name: "task_ks".into(),
                Id: 1,
            }),
        )
        .unwrap(),
        calls: Mutex::new(Vec::new()),
    });
    let object_store = Arc::new(astersql_objstore::azblob::MemoryStorage::default());
    let runtime = Arc::new(crate::ConfiguredEncodeSortRuntime {
        ControllerServices: Arc::new(|| unreachable!()),
        ImporterService: Arc::new(|| unreachable!()),
        SharedImporterService: Arc::new(std::sync::OnceLock::new()),
        ObjectStore: object_store.clone(),
        ObjectStoreFactory: None,
        LoggerFactory: Arc::new(|| unreachable!()),
        LocalEngines: None,
        Collector: None,
        WorkerFactory: None,
    });
    let meta = crate::TaskMeta::default().Marshal().unwrap();
    let stages = [
        step::ImportStepImport,
        step::ImportStepEncodeAndSort,
        step::ImportStepMergeSort,
        step::ImportStepWriteAndIngest,
        step::ImportStepPostProcess,
        step::ImportStepCollectConflicts,
        step::ImportStepConflictResolution,
        step::ImportStepQuery,
    ];
    for stage in stages {
        let mut task = crate::task_executor::NodeFrameworkTask(2, 1, meta.clone(), stage);
        task.TaskBase.Keyspace = "another_ks".into();
        assert!(
            crate::task_executor::GetImportStepExecutor(&task, runtime.clone(), host.as_ref())
                .is_ok()
        );
    }
    assert_eq!(
        *host.calls.lock().unwrap(),
        stages
            .into_iter()
            .filter(|stage| *stage != step::ImportStepEncodeAndSort
                && *stage != step::ImportStepMergeSort
                && *stage != step::ImportStepWriteAndIngest
                && *stage != step::ImportStepQuery)
            .collect::<Vec<_>>()
    );
    let unknown = crate::task_executor::NodeFrameworkTask(2, 1, meta, 0);
    assert!(
        crate::task_executor::GetImportStepExecutor(&unknown, runtime.clone(), host.as_ref())
            .is_err()
    );
    let invalid = crate::task_executor::NodeFrameworkTask(2, 1, Vec::new(), step::ImportStepImport);
    assert!(
        crate::task_executor::GetImportStepExecutor(&invalid, runtime.clone(), host.as_ref())
            .is_err()
    );
    struct Retry;
    impl astersql_dxf_framework_taskexecutor::Extension for Retry {
        fn IsIdempotent(&self, _: &astersql_dxf_framework_taskexecutor::Subtask) -> bool {
            false
        }
        fn GetStepExecutor(
            &self,
            _: &astersql_dxf_framework_taskexecutor::Task,
        ) -> astersql_dxf_framework_taskexecutor::Result<
            Arc<dyn astersql_dxf_framework_taskexecutor::StepExecutor>,
        > {
            Err(astersql_dxf_framework_taskexecutor::ExecutorError(
                "unreachable".into(),
            ))
        }
        fn IsRetryableError(&self, _: &astersql_dxf_framework_taskexecutor::ExecutorError) -> bool {
            false
        }
    }
    let extension = crate::task_executor::ImportTaskExtension {
        Runtime: runtime,
        Host: host,
        NodeResource: astersql_dxf_framework_taskexecutor::NodeResource {
            TotalCPU: 1,
            TotalMem: 4 * 1024 * 1024,
            TotalDisk: 0,
        },
        RetryPolicy: Arc::new(Retry),
    };
    let node_task = astersql_dxf_framework_taskexecutor::Task {
        TaskBase: astersql_dxf_framework_taskexecutor::TaskBase {
            ID: 2,
            Type: "ImportInto".into(),
            Step: step::ImportStepMergeSort,
            RequiredSlots: 1,
            ..Default::default()
        },
        Meta: crate::TaskMeta::default().Marshal().unwrap(),
    };
    let node_step =
        astersql_dxf_framework_taskexecutor::Extension::GetStepExecutor(&extension, &node_task)
            .unwrap();
    assert!(
        astersql_dxf_framework_taskexecutor::Extension::IsIdempotent(
            &extension,
            &astersql_dxf_framework_taskexecutor::Subtask::default()
        )
    );
    let mut node_meta = crate::MergeSortStepMeta::default();
    node_meta.KVGroup = "data".into();
    let mut node_subtask = astersql_dxf_framework_taskexecutor::Subtask {
        SubtaskBase: astersql_dxf_framework_taskexecutor::SubtaskBase {
            ID: 9,
            TaskID: 2,
            Step: step::ImportStepMergeSort,
            ExecID: "node".into(),
            ..Default::default()
        },
        Meta: node_meta.Marshal().unwrap(),
    };
    let context = astersql_dxf_framework_taskexecutor::Context::Background();
    node_step.Init(&context).unwrap();
    node_step.RunSubtask(&context, &mut node_subtask).unwrap();
    let inline: serde_json::Value = serde_json::from_slice(&node_subtask.Meta).unwrap();
    assert_eq!(inline["ExternalPath"], "2/9/meta.json");
    node_step.Cleanup(&context).unwrap();
    use astersql_objstore_storeapi::{Context as ObjectContext, Storage};
    assert!(
        object_store
            .FileExists(&ObjectContext::default(), "2/9/meta.json")
            .unwrap()
    );
}

#[test]
fn merge_sort_step_persists_go_external_meta_even_without_input_files() {
    use astersql_dxf_framework_proto::{step, subtask};
    use astersql_dxf_framework_taskexecutor_execute as execute;
    use astersql_objstore_storeapi::{Context as ObjectContext, Storage};
    use std::sync::Arc;

    let store = Arc::new(astersql_objstore::azblob::MemoryStorage::default());
    let runtime = Arc::new(crate::ConfiguredEncodeSortRuntime {
        ControllerServices: Arc::new(|| unreachable!()),
        ImporterService: Arc::new(|| unreachable!()),
        SharedImporterService: Arc::new(std::sync::OnceLock::new()),
        ObjectStore: store.clone(),
        ObjectStoreFactory: None,
        LoggerFactory: Arc::new(|| unreachable!()),
        LocalEngines: None,
        Collector: None,
        WorkerFactory: None,
    });
    let task_meta = crate::TaskMeta::default();
    let task = crate::task_executor::NodeFrameworkTask(
        2,
        1,
        task_meta.Marshal().unwrap(),
        step::ImportStepMergeSort,
    );
    let mut executor = crate::task_executor::NewMergeSortStepExecutor(2, task_meta, runtime);
    execute::SetFrameworkInfo(
        Some(&mut executor),
        &task,
        Arc::new(subtask::StepResource {
            CPU: subtask::NewAllocatable(1),
            Mem: subtask::NewAllocatable(4 * 1024 * 1024),
        }),
        None,
        None,
    );
    let mut meta = crate::MergeSortStepMeta::default();
    meta.KVGroup = crate::proto::DATA_KV_GROUP.into();
    let mut subtask = subtask::NewSubtask(
        step::ImportStepMergeSort,
        2,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        meta.Marshal().unwrap(),
        1,
    );
    subtask.SubtaskBase.ID = 3;
    execute::StepExecutor::Init(&mut executor, execute::Context::new()).unwrap();
    execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut subtask)
        .unwrap();
    let inline: serde_json::Value = serde_json::from_slice(&subtask.Meta).unwrap();
    assert_eq!(inline["ExternalPath"], "2/3/meta.json");
    let external = store
        .ReadFile(&ObjectContext::default(), "2/3/meta.json")
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&external).unwrap();
    assert_eq!(value["kv-group"], "data");
    assert_eq!(value["data-files"], serde_json::json!([]));
    let sink = Arc::new(crate::ObjectStoreWriterSink::new(
        store.clone(),
        astersql_lightning_backend_encode::Context::default(),
    ));
    let mut writer = astersql_ingestor_simplesst::writer::WriterBuilder::new().build_with_sink(
        sink,
        "merge-fixture",
        "data",
    );
    for key in 0..8 {
        writer.write_row(&[key], &[key + 10]).unwrap();
    }
    let data_files = writer
        .close()
        .unwrap()
        .MultipleFilesStats
        .into_iter()
        .flat_map(|stat| stat.Filenames.into_iter().map(|paths| paths[0].clone()))
        .collect();
    let mut nonempty = crate::MergeSortStepMeta::default();
    nonempty.KVGroup = "data".into();
    nonempty.DataFiles = data_files;
    let mut second = subtask::NewSubtask(
        step::ImportStepMergeSort,
        2,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        nonempty.Marshal().unwrap(),
        1,
    );
    second.SubtaskBase.ID = 4;
    execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut second).unwrap();
    let external = store
        .ReadFile(&ObjectContext::default(), "2/4/meta.json")
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&external).unwrap();
    assert_eq!(value["total-kv-cnt"], 8);
    assert_ne!(value["multiple-files-stats"], serde_json::json!([]));
    let mut invalid = subtask::NewSubtask(
        step::ImportStepMergeSort,
        2,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        br#"{"kv-group":"data","data-files":42}"#.to_vec(),
        1,
    );
    invalid.SubtaskBase.ID = 5;
    assert!(
        execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut invalid)
            .is_err()
    );
    execute::StepExecutor::Cleanup(&mut executor, execute::Context::new()).unwrap();
}

#[test]
fn port_373679dd4d_write_ingest_step_orders_ownership_and_conflict_metadata() {
    use astersql_dxf_framework_proto::{step, subtask};
    use astersql_dxf_framework_taskexecutor_execute as execute;
    use astersql_objstore_storeapi::{Context as ObjectContext, Storage};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    struct Backend {
        events: Arc<Mutex<Vec<&'static str>>>,
        count: AtomicU64,
        fail_import: std::sync::atomic::AtomicBool,
        fail_version: std::sync::atomic::AtomicBool,
    }
    impl crate::task_executor::WriteIngestBackend for Backend {
        fn SetCollector(&self, collector: Arc<dyn execute::Collector + Send + Sync>) {
            self.events.lock().unwrap().push("collector");
            collector.Processed(10, 2);
        }
        fn CurrentVersion(&self) -> anyhow::Result<u64> {
            self.events.lock().unwrap().push("version");
            if self.fail_version.load(Ordering::Relaxed) {
                anyhow::bail!("version failed");
            }
            Ok(99)
        }
        fn NewExternalEngine(
            &self,
            request: &crate::task_executor::WriteIngestRequest,
            concurrency: usize,
        ) -> anyhow::Result<Box<dyn crate::task_executor::WriteIngestEngine>> {
            assert!(request.TS == 42 || request.TS == 99);
            assert_eq!(request.TotalKVCount, 0);
            assert_eq!(concurrency, 1);
            assert_eq!(request.KVGroup, "data");
            assert_eq!(request.JobKeys, vec![vec![1]]);
            assert_eq!(
                request.OnDup,
                astersql_ingestor_engineapi::OnDuplicateKeyError
            );
            self.events.lock().unwrap().push("new-engine");
            Ok(Box::new(Port373679Engine {
                events: self.events.clone(),
                count: self.count.load(Ordering::Relaxed),
            }))
        }
        fn IngestExternalEngine(
            &self,
            _: &dyn crate::task_executor::WriteIngestEngine,
            size: i64,
            keys: i64,
        ) -> anyhow::Result<()> {
            assert_eq!(size, 96 * 1024 * 1024);
            assert_eq!(keys, 960_000);
            self.events.lock().unwrap().push("import");
            if self.fail_import.load(Ordering::Relaxed) {
                anyhow::bail!("ingest failed");
            }
            Ok(())
        }
        fn Close(&self) {
            self.events.lock().unwrap().push("close-backend");
        }
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(Backend {
        events: events.clone(),
        count: AtomicU64::new(0),
        fail_import: Default::default(),
        fail_version: Default::default(),
    });
    let store = Arc::new(port373679_store::Store::default());
    let runtime = Arc::new(crate::ConfiguredEncodeSortRuntime {
        ControllerServices: Arc::new(|| unreachable!()),
        ImporterService: Arc::new(|| unreachable!()),
        SharedImporterService: Arc::new(std::sync::OnceLock::new()),
        ObjectStore: store.clone(),
        ObjectStoreFactory: None,
        LoggerFactory: Arc::new(|| unreachable!()),
        LocalEngines: None,
        Collector: None,
        WorkerFactory: None,
    });
    let task_meta = crate::TaskMeta::default();
    let task = crate::task_executor::NodeFrameworkTask(
        7,
        1,
        task_meta.Marshal().unwrap(),
        step::ImportStepWriteAndIngest,
    );
    let mut executor =
        crate::task_executor::NewWriteAndIngestStepExecutor(7, task_meta, runtime, backend.clone());
    execute::SetFrameworkInfo(
        Some(&mut executor),
        &task,
        Arc::new(subtask::StepResource {
            CPU: subtask::NewAllocatable(1),
            Mem: subtask::NewAllocatable(8 * 1024 * 1024),
        }),
        None,
        None,
    );
    let mut meta = crate::WriteIngestStepMeta::default();
    meta.KVGroup = "data".into();
    meta.TS = 42;
    meta.RangeSplitKeys = vec![vec![1]];
    let mut wire: serde_json::Value = serde_json::from_slice(&meta.Marshal().unwrap()).unwrap();
    wire["range-job-keys"] = serde_json::Value::Null;
    let bytes = serde_json::to_vec(&wire).unwrap();
    let mut first = subtask::NewSubtask(
        step::ImportStepWriteAndIngest,
        7,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        bytes.clone(),
        1,
    );
    first.SubtaskBase.ID = 1;
    execute::StepExecutor::Init(&mut executor, execute::Context::new()).unwrap();
    execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut first).unwrap();
    assert_eq!(first.Meta, bytes);
    assert!(
        !store
            .FileExists(&ObjectContext::default(), "7/1/meta.json")
            .unwrap()
    );
    backend.count.store(2, Ordering::Relaxed);
    let mut second = subtask::NewSubtask(
        step::ImportStepWriteAndIngest,
        7,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        bytes,
        1,
    );
    second.SubtaskBase.ID = 2;
    execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut second).unwrap();
    let inline: serde_json::Value = serde_json::from_slice(&second.Meta).unwrap();
    assert_eq!(inline["ExternalPath"], "7/2/meta.json");
    assert_eq!(inline["recorded-conflict-kv-count"], 2);
    assert!(
        store
            .FileExists(&ObjectContext::default(), "7/2/meta.json")
            .unwrap()
    );
    let summary = execute::StepExecutor::RealtimeSummary(&mut executor).unwrap();
    assert_eq!(summary.Processed.load(Ordering::Relaxed), 20);
    assert_eq!(summary.RowCnt.load(Ordering::Relaxed), 4);
    let before = events.lock().unwrap().len();
    let mut invalid = subtask::NewSubtask(
        step::ImportStepWriteAndIngest,
        7,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        br#"{"kv-group":"data","range-split-keys":["invalid!"]}"#.to_vec(),
        1,
    );
    invalid.SubtaskBase.ID = 3;
    assert!(
        execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut invalid)
            .is_err()
    );
    assert_eq!(events.lock().unwrap().len(), before);

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "collector",
            "new-engine",
            "import",
            "conflict",
            "close-engine",
            "collector",
            "new-engine",
            "import",
            "conflict",
            "close-engine",
        ]
    );
    events.lock().unwrap().clear();
    backend.count.store(0, Ordering::Relaxed);
    let mut legacy = subtask::NewSubtask(
        step::ImportStepWriteAndIngest,
        7,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        vec![],
        1,
    );
    legacy.SubtaskBase.ID = 4;
    let mut legacy_meta = meta.clone();
    legacy_meta.TS = 0;
    let mut legacy_wire: serde_json::Value =
        serde_json::from_slice(&legacy_meta.Marshal().unwrap()).unwrap();
    legacy_wire["range-job-keys"] = serde_json::Value::Null;
    legacy.Meta = serde_json::to_vec(&legacy_wire).unwrap();
    execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut legacy).unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "version",
            "collector",
            "new-engine",
            "import",
            "conflict",
            "close-engine"
        ]
    );
    events.lock().unwrap().clear();
    backend.fail_version.store(true, Ordering::Relaxed);
    let error =
        execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut legacy)
            .unwrap_err();
    assert!(error.to_string().contains("version failed"));
    assert_eq!(*events.lock().unwrap(), vec!["version"]);
    backend.fail_version.store(false, Ordering::Relaxed);
    backend.fail_import.store(true, Ordering::Relaxed);
    events.lock().unwrap().clear();
    let error =
        execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut legacy)
            .unwrap_err();
    assert!(error.to_string().contains("ingest failed"));
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "version",
            "collector",
            "new-engine",
            "import",
            "close-engine"
        ]
    );
    backend.fail_import.store(false, Ordering::Relaxed);
    backend.count.store(2, Ordering::Relaxed);
    store.fail.store(true, Ordering::Relaxed);
    events.lock().unwrap().clear();
    let before = legacy.Meta.clone();
    let error =
        execute::StepExecutor::RunSubtask(&mut executor, execute::Context::new(), &mut legacy)
            .unwrap_err();
    assert!(error.to_string().contains("metadata write failed"));
    assert_eq!(legacy.Meta, before);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "version",
            "collector",
            "new-engine",
            "import",
            "conflict",
            "close-engine"
        ]
    );
    execute::StepExecutor::Cleanup(&mut executor, execute::Context::new()).unwrap();
}
#[test]
fn encode_sort_step_dispatch_runs_and_persists_external_subtask_meta() {
    use astersql_dxf_framework_proto::{step, subtask, task::Task};
    use astersql_dxf_framework_taskexecutor_execute as execute;
    use astersql_objstore::azblob::MemoryStorage as NewMemStorage;
    use astersql_objstore_storeapi::{
        Context as ObjectContext, ReaderOption, Storage, WalkOption, WriterOption,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingWorker(Arc<AtomicUsize>);
    impl crate::EncodeSortWorker for CountingWorker {
        fn HandleTask(&mut self, task: crate::EncodeSortTask) -> Result<(), String> {
            if task.Chunk.Path != "source.csv" {
                return Err("unexpected chunk".into());
            }
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn Close(&mut self) -> Result<(), String> {
            Ok(())
        }
    }
    struct ClosingStore {
        inner: Arc<NewMemStorage>,
        closes: Arc<AtomicUsize>,
    }
    impl Storage for ClosingStore {
        fn WriteFile(&self, ctx: &ObjectContext, name: &str, data: &[u8]) -> anyhow::Result<()> {
            self.inner.WriteFile(ctx, name, data)
        }
        fn ReadFile(&self, ctx: &ObjectContext, name: &str) -> anyhow::Result<Vec<u8>> {
            self.inner.ReadFile(ctx, name)
        }
        fn FileExists(&self, ctx: &ObjectContext, name: &str) -> anyhow::Result<bool> {
            self.inner.FileExists(ctx, name)
        }
        fn DeleteFile(&self, ctx: &ObjectContext, name: &str) -> anyhow::Result<()> {
            self.inner.DeleteFile(ctx, name)
        }
        fn Open(
            &self,
            ctx: &ObjectContext,
            path: &str,
            opt: Option<&ReaderOption>,
        ) -> anyhow::Result<Box<dyn astersql_objstore::objectio::Reader>> {
            self.inner.Open(ctx, path, opt)
        }
        fn DeleteFiles(&self, ctx: &ObjectContext, names: &[String]) -> anyhow::Result<()> {
            self.inner.DeleteFiles(ctx, names)
        }
        fn WalkDir(
            &self,
            ctx: &ObjectContext,
            opt: Option<&WalkOption>,
            callback: &mut dyn FnMut(&str, i64) -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.inner.WalkDir(ctx, opt, callback)
        }
        fn URI(&self) -> String {
            self.inner.URI()
        }
        fn Create(
            &self,
            ctx: &ObjectContext,
            path: &str,
            opt: Option<&WriterOption>,
        ) -> anyhow::Result<Box<dyn astersql_objstore::objectio::Writer>> {
            self.inner.Create(ctx, path, opt)
        }
        fn Rename(&self, ctx: &ObjectContext, old: &str, new: &str) -> anyhow::Result<()> {
            self.inner.Rename(ctx, old, new)
        }
        fn PresignFile(
            &self,
            ctx: &ObjectContext,
            path: &str,
            expire: std::time::Duration,
        ) -> anyhow::Result<String> {
            self.inner.PresignFile(ctx, path, expire)
        }
        fn Close(&self) {
            self.closes.fetch_add(1, Ordering::Relaxed);
        }
    }

    let (logger, logs) = astersql_lightning_log::testlogger::MakeTestLogger([]);
    let count = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(NewMemStorage::default());
    let closes = Arc::new(AtomicUsize::new(0));
    let runtime = Arc::new(crate::ConfiguredEncodeSortRuntime {
        ControllerServices: Arc::new(|| unreachable!()),
        ImporterService: Arc::new(|| unreachable!()),
        SharedImporterService: Arc::new(std::sync::OnceLock::new()),
        ObjectStore: store.clone(),
        ObjectStoreFactory: Some(Arc::new({
            let store = store.clone();
            let closes = closes.clone();
            move || {
                Ok(Arc::new(ClosingStore {
                    inner: store.clone(),
                    closes: closes.clone(),
                }))
            }
        })),
        LoggerFactory: Arc::new(move || logger.clone()),
        LocalEngines: None,
        Collector: None,
        WorkerFactory: Some(Arc::new({
            let count = count.clone();
            move || Ok(Box::new(CountingWorker(count.clone())))
        })),
    });
    let mut task_meta = crate::TaskMeta::default();
    task_meta.Plan.CloudStorageURI = "s3://bucket/import".into();
    let task = crate::task_executor::NodeFrameworkTask(
        11,
        1,
        task_meta.Marshal().unwrap(),
        step::ImportStepEncodeAndSort,
    );
    let mut executor = crate::GetEncodeSortStepExecutor(&task, runtime.clone()).unwrap();
    execute::SetFrameworkInfo(
        Some(executor.as_mut()),
        &task,
        Arc::new(subtask::StepResource {
            CPU: subtask::NewAllocatable(1),
            Mem: subtask::NewAllocatable(4 * 1024 * 1024),
        }),
        None,
        None,
    );
    let mut meta = crate::ImportStepMeta::default();
    meta.Chunks.push(astersql_executor_importer::Chunk {
        Path: "source.csv".into(),
        ..Default::default()
    });
    store
        .WriteFile(
            &ObjectContext::default(),
            "input/meta.json",
            &meta.Marshal().unwrap(),
        )
        .unwrap();
    meta.Chunks.clear(); // Only external metadata carries the real chunk list.
    meta.BaseExternalMeta.ExternalPath = "input/meta.json".into();
    let mut subtask = subtask::NewSubtask(
        step::ImportStepEncodeAndSort,
        11,
        astersql_dxf_framework_proto::r#type::ImportInto,
        "node".into(),
        1,
        meta.Marshal().unwrap(),
        1,
    );
    executor.Init(execute::Context::new()).unwrap();
    executor
        .RunSubtask(execute::Context::new(), &mut subtask)
        .unwrap();
    let starts = logs
        .lines()
        .into_iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(&line).unwrap())
        .filter(|entry| entry["$msg"] == "start processing chunks")
        .collect::<Vec<_>>();
    assert_eq!(
        starts.len(),
        1,
        "must log after reading external chunk metadata"
    );
    assert_eq!(starts[0]["chunkCount"], 1);
    assert_eq!(count.load(Ordering::Relaxed), 1);
    let inline = crate::ImportStepMeta::Unmarshal(&subtask.Meta).unwrap();
    assert_eq!(inline.BaseExternalMeta.ExternalPath, "11/0/meta.json");
    let bytes = store
        .ReadFile(&ObjectContext::default(), "11/0/meta.json")
        .unwrap();
    let external = crate::ImportStepMeta::Unmarshal(&bytes).unwrap();
    assert_eq!(external.Chunks[0].Path, "source.csv");
    executor.Cleanup(execute::Context::new()).unwrap();
    assert_eq!(closes.load(Ordering::Relaxed), 1);

    struct OtherSteps;
    impl astersql_dxf_framework_taskexecutor::Extension for OtherSteps {
        fn IsIdempotent(&self, _: &astersql_dxf_framework_taskexecutor::Subtask) -> bool {
            false
        }
        fn GetStepExecutor(
            &self,
            _: &astersql_dxf_framework_taskexecutor::Task,
        ) -> astersql_dxf_framework_taskexecutor::Result<
            Arc<dyn astersql_dxf_framework_taskexecutor::StepExecutor>,
        > {
            Ok(Arc::new(
                astersql_dxf_framework_taskexecutor::BaseStepExecutor,
            ))
        }
        fn IsRetryableError(&self, _: &astersql_dxf_framework_taskexecutor::ExecutorError) -> bool {
            false
        }
    }
    let extension = crate::ImportEncodeExtension {
        Runtime: runtime,
        NodeResource: astersql_dxf_framework_taskexecutor::NodeResource {
            TotalCPU: 1,
            TotalMem: 4 * 1024 * 1024,
            TotalDisk: 0,
        },
        OtherSteps: Arc::new(OtherSteps),
    };
    assert!(
        astersql_dxf_framework_taskexecutor::Extension::IsIdempotent(
            &extension,
            &astersql_dxf_framework_taskexecutor::Subtask::default()
        )
    );
    let node_task = astersql_dxf_framework_taskexecutor::Task {
        TaskBase: astersql_dxf_framework_taskexecutor::TaskBase {
            ID: 11,
            Type: "ImportInto".into(),
            Step: step::ImportStepEncodeAndSort as i64,
            RequiredSlots: 1,
            ..Default::default()
        },
        Meta: task.Meta.clone(),
    };
    let node_step =
        astersql_dxf_framework_taskexecutor::Extension::GetStepExecutor(&extension, &node_task)
            .unwrap();
    let mut node_subtask = astersql_dxf_framework_taskexecutor::Subtask {
        SubtaskBase: astersql_dxf_framework_taskexecutor::SubtaskBase {
            ID: 9,
            TaskID: 11,
            Step: step::ImportStepEncodeAndSort as i64,
            ExecID: "node".into(),
            ..Default::default()
        },
        Meta: meta.Marshal().unwrap(),
    };
    let node_context = astersql_dxf_framework_taskexecutor::Context::Background();
    node_step.Init(&node_context).unwrap();
    node_step
        .RunSubtask(&node_context, &mut node_subtask)
        .unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 2);
    let node_inline = crate::ImportStepMeta::Unmarshal(&node_subtask.Meta).unwrap();
    assert_eq!(node_inline.BaseExternalMeta.ExternalPath, "11/9/meta.json");
    let node_external = store
        .ReadFile(&ObjectContext::default(), "11/9/meta.json")
        .unwrap();
    assert_eq!(
        crate::ImportStepMeta::Unmarshal(&node_external)
            .unwrap()
            .Chunks[0]
            .Path,
        "source.csv"
    );
    node_step.Cleanup(&node_context).unwrap();
    assert_eq!(closes.load(Ordering::Relaxed), 2);
}

use crate::{getOnDupForConflictedKV, getOnDupForIndex, getOnDupForKVGroup};
use astersql_executor_importer::{GenKVIndex, OnDupKeyModeCapture, OnDupKeyModeError};
use astersql_ingestor_engineapi::{
    OnDuplicateKeyError, OnDuplicateKeyRecord, OnDuplicateKeyRemove,
};
use std::collections::HashMap;

/// Capture 模式下：data/唯一索引记冲突，非唯一索引 Remove；非法组名报错。
#[test]
fn duplicate_key_policy_distinguishes_data_unique_and_non_unique_groups() {
    assert_eq!(
        getOnDupForConflictedKV(OnDupKeyModeCapture),
        OnDuplicateKeyRecord
    );
    assert_eq!(
        getOnDupForConflictedKV(OnDupKeyModeError),
        OnDuplicateKeyError
    );
    let indices = HashMap::from([
        (
            1,
            GenKVIndex {
                name: "u".to_string(),
                Unique: true,
            },
        ),
        (
            2,
            GenKVIndex {
                name: "i".to_string(),
                Unique: false,
            },
        ),
    ]);
    assert_eq!(
        getOnDupForIndex(&indices, 1, OnDupKeyModeCapture).unwrap(),
        OnDuplicateKeyRecord
    );
    assert_eq!(
        getOnDupForIndex(&indices, 2, OnDupKeyModeCapture).unwrap(),
        OnDuplicateKeyRemove
    );
    assert_eq!(
        getOnDupForKVGroup(&indices, "data", OnDupKeyModeCapture).unwrap(),
        OnDuplicateKeyRecord
    );
    assert!(getOnDupForKVGroup(&indices, "missing", OnDupKeyModeCapture).is_err());
}

#[test]
fn parquet_concurrency_estimate_receives_largest_file_exact_size_and_keeps_fallbacks() {
    use crate::task_executor::parquet_reader_concurrency;
    use astersql_executor_importer::Chunk;
    use astersql_lightning_mydump::SourceType;
    let chunks = [
        Chunk {
            Path: "small.parquet".into(),
            FileSize: 64,
            Type: SourceType::Parquet,
            ..Default::default()
        },
        Chunk {
            Path: "large.parquet".into(),
            FileSize: 256,
            Type: SourceType::Parquet,
            ..Default::default()
        },
    ];
    assert_eq!(
        parquet_reader_concurrency(&chunks, 8, 1000, |path, size| {
            assert_eq!(path, "large.parquet");
            assert_eq!(size, 256);
            Ok(100)
        }),
        3
    );
    assert_eq!(
        parquet_reader_concurrency(&chunks, 8, 1000, |_, _| Err("cannot read source".into())),
        8
    );
    assert_eq!(
        parquet_reader_concurrency(&chunks, 8, 1000, |_, _| Ok(0)),
        8
    );
    assert_eq!(
        parquet_reader_concurrency(&chunks, 8, 10, |_, _| Ok(100)),
        1
    );
    assert_eq!(
        parquet_reader_concurrency(&[], 8, 1000, |_, _| panic!("no parquet")),
        8
    );
    assert_eq!(
        parquet_reader_concurrency(
            &[Chunk {
                Type: SourceType::Csv,
                ..Default::default()
            }],
            8,
            1000,
            |_, _| panic!("no parquet")
        ),
        8
    );
}

#[test]
fn planner_external_meta_preserves_inline_group_and_timestamp() {
    use astersql_objstore_storeapi::{Context, Storage};
    let store: astersql_objstore_storeapi::StorageRef =
        std::sync::Arc::new(astersql_objstore::azblob::MemoryStorage::default());
    store
        .WriteFile(
            &Context::default(),
            "merge.json",
            br#"{"data-files":[],"total-kv-cnt":3}"#,
        )
        .unwrap();
    let merge = crate::task_executor::readMergeSortMeta(
        br#"{"ExternalPath":"merge.json","kv-group":"data","recorded-conflict-kv-count":2}"#,
        &store,
    )
    .unwrap();
    assert_eq!(merge.KVGroup, "data");
    assert_eq!(merge.RecordedConflictKVCount, 2);
    assert_eq!(merge.SortedKVMeta.TotalKVCnt, 3);
    store
        .WriteFile(
            &Context::default(),
            "ingest.json",
            br#"{"range-job-keys":["AQ==","BA=="],"sorted-kv-meta":{"total-kv-cnt":3}}"#,
        )
        .unwrap();
    let (ingest, has_keys) = crate::task_executor::readWriteIngestMeta(
        br#"{"ExternalPath":"ingest.json","kv-group":"data","ts":42}"#,
        &store,
    )
    .unwrap();
    assert!(has_keys);
    assert_eq!(ingest.KVGroup, "data");
    assert_eq!(ingest.TS, 42);
    assert_eq!(ingest.RangeJobKeys, vec![vec![1], vec![4]]);
    assert_eq!(ingest.SortedKVMeta.TotalKVCnt, 3);
}

struct Port373679Engine {
    events: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    count: u64,
}
impl crate::task_executor::WriteIngestEngine for Port373679Engine {
    fn Source(&self) -> std::sync::Arc<dyn astersql_ingestor_engineapi::Engine> {
        panic!("RPC boundary test does not load data; native backend tests cover the real source")
    }
    fn GetTotalLoadedKVsCount(&self) -> i64 {
        0
    }
    fn WorkerConcurrency(&self) -> usize {
        1
    }
    fn ConflictInfo(&self) -> astersql_ingestor_engineapi::ConflictInfo {
        self.events.lock().unwrap().push("conflict");
        astersql_ingestor_engineapi::ConflictInfo {
            Count: self.count,
            Files: vec![],
        }
    }
    fn Close(&self) -> anyhow::Result<()> {
        self.events.lock().unwrap().push("close-engine");
        Err(anyhow::anyhow!("close warning"))
    }
}

mod port373679_store {
    use astersql_objstore_storeapi::{Context, ReaderOption, Storage, WalkOption, WriterOption};
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    pub struct Store {
        inner: astersql_objstore::azblob::MemoryStorage,
        pub fail: AtomicBool,
    }
    impl Storage for Store {
        fn WriteFile(&self, c: &Context, n: &str, b: &[u8]) -> anyhow::Result<()> {
            if self.fail.load(Ordering::Relaxed) {
                anyhow::bail!("metadata write failed");
            }
            self.inner.WriteFile(c, n, b)
        }
        fn ReadFile(&self, c: &Context, n: &str) -> anyhow::Result<Vec<u8>> {
            self.inner.ReadFile(c, n)
        }
        fn FileExists(&self, c: &Context, n: &str) -> anyhow::Result<bool> {
            self.inner.FileExists(c, n)
        }
        fn DeleteFile(&self, c: &Context, n: &str) -> anyhow::Result<()> {
            self.inner.DeleteFile(c, n)
        }
        fn Open(
            &self,
            c: &Context,
            n: &str,
            o: Option<&ReaderOption>,
        ) -> anyhow::Result<Box<dyn astersql_objstore::objectio::Reader>> {
            self.inner.Open(c, n, o)
        }
        fn DeleteFiles(&self, c: &Context, n: &[String]) -> anyhow::Result<()> {
            self.inner.DeleteFiles(c, n)
        }
        fn WalkDir(
            &self,
            c: &Context,
            o: Option<&WalkOption>,
            f: &mut dyn FnMut(&str, i64) -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.inner.WalkDir(c, o, f)
        }
        fn URI(&self) -> String {
            self.inner.URI()
        }
        fn Create(
            &self,
            c: &Context,
            n: &str,
            o: Option<&WriterOption>,
        ) -> anyhow::Result<Box<dyn astersql_objstore::objectio::Writer>> {
            self.inner.Create(c, n, o)
        }
        fn Rename(&self, c: &Context, a: &str, b: &str) -> anyhow::Result<()> {
            self.inner.Rename(c, a, b)
        }
        fn PresignFile(
            &self,
            c: &Context,
            n: &str,
            d: std::time::Duration,
        ) -> anyhow::Result<String> {
            self.inner.PresignFile(c, n, d)
        }
        fn Close(&self) {
            self.inner.Close()
        }
    }
}
